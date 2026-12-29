//! Project scripts (`packages/contracts/src/project.ts`, `packages/shared/src/projectScripts.ts`).
//!
//! T3 runs these in managed terminals; until the PTY layer exists, [`run_project_script`] runs
//! one as a plain child process with the same cwd and environment.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Command;

use crate::error::Result;
use crate::project_file::ProjectScriptIcon;

/// A stored project script (`ProjectScript`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectScript {
    pub id: String,
    pub name: String,
    pub command: String,
    pub icon: ProjectScriptIcon,
    pub run_on_worktree_create: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_on_settle: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_on_settle: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#async: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_open_preview: Option<bool>,
}

/// The script run when a worktree is created: the first with `runOnWorktreeCreate`.
pub fn setup_project_script(scripts: &[ProjectScript]) -> Option<&ProjectScript> {
    scripts.iter().find(|s| s.run_on_worktree_create)
}

/// The script run when a thread settles: the first with `runOnSettle`.
pub fn settle_project_script(scripts: &[ProjectScript]) -> Option<&ProjectScript> {
    scripts.iter().find(|s| s.run_on_settle == Some(true))
}

/// Where and with what extra environment a script runs.
#[derive(Debug, Clone)]
pub struct ScriptContext<'a> {
    pub project_root: &'a Path,
    pub worktree_path: Option<&'a Path>,
    pub extra_env: BTreeMap<String, String>,
}

/// `projectScriptCwd`: the worktree when there is one, else the project root.
pub fn project_script_cwd<'a>(ctx: &ScriptContext<'a>) -> &'a Path {
    ctx.worktree_path.unwrap_or(ctx.project_root)
}

/// `projectScriptRuntimeEnv`: `T3CODE_PROJECT_ROOT`, `T3CODE_WORKTREE_PATH` (when in a
/// worktree), then `extra_env` on top.
pub fn project_script_runtime_env(ctx: &ScriptContext<'_>) -> BTreeMap<String, String> {
    let mut env = BTreeMap::from([(
        "T3CODE_PROJECT_ROOT".to_string(),
        ctx.project_root.to_string_lossy().into_owned(),
    )]);
    if let Some(wt) = ctx.worktree_path.filter(|p| !p.as_os_str().is_empty()) {
        env.insert(
            "T3CODE_WORKTREE_PATH".into(),
            wt.to_string_lossy().into_owned(),
        );
    }
    env.extend(ctx.extra_env.clone());
    env
}

/// A shell command for `script` with the right cwd and env, for callers that manage the process.
pub fn project_script_command(script: &ProjectScript, ctx: &ScriptContext<'_>) -> Command {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
    let mut cmd = Command::new(shell);
    cmd.arg("-c")
        .arg(&script.command)
        .current_dir(project_script_cwd(ctx))
        .envs(project_script_runtime_env(ctx))
        .stdin(Stdio::null())
        .kill_on_drop(true);
    cmd
}

/// The result of [`run_project_script`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptRun {
    /// `None` when killed by a signal.
    pub exit_code: Option<i32>,
    /// stdout followed by stderr.
    pub output: String,
}

/// Start `script`, collecting its output; [`wait_project_script`] finishes it. An error means
/// it never started (no shell, or its cwd cannot be entered).
pub fn start_project_script(
    script: &ProjectScript,
    ctx: &ScriptContext<'_>,
) -> Result<tokio::process::Child> {
    let mut cmd = project_script_command(script, ctx);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    Ok(cmd.spawn()?)
}

/// Wait for a script [`start_project_script`] started, and for all its output. `ended` is called
/// once the script itself is over: what it started, such as a server, can keep the output open.
pub async fn wait_project_script(
    mut child: tokio::process::Child,
    ended: impl FnOnce(),
) -> Result<ScriptRun> {
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let exit = async {
        let status = child.wait().await;
        ended();
        status
    };
    let (status, stdout, stderr) = tokio::try_join!(exit, read_all(stdout), read_all(stderr))?;
    let mut output = String::from_utf8_lossy(&stdout).into_owned();
    output.push_str(&String::from_utf8_lossy(&stderr));
    Ok(ScriptRun {
        exit_code: status.code(),
        output,
    })
}

async fn read_all(pipe: Option<impl AsyncRead + Unpin>) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut bytes).await?;
    }
    Ok(bytes)
}

/// Run `script` to completion and collect its output.
pub async fn run_project_script(
    script: &ProjectScript,
    ctx: &ScriptContext<'_>,
) -> Result<ScriptRun> {
    wait_project_script(start_project_script(script, ctx)?, || {}).await
}
