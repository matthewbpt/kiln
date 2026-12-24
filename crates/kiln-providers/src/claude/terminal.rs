//! Claude Code's own CLI, for a Terminal thread. This is the one place that says how it is
//! launched: its arguments, and the files that go with one launch.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::ClaudeAdapterConfig;
use super::args::{T3_MCP_TOOL_WILDCARD, effort, mcp_config, permission_mode, thinking_enabled};
use crate::error::{ProviderError, Result};
use crate::provider::{NativeThread, TerminalLaunch};
use crate::transport::LaunchSpec;

/// What a Claude Code session sets for the programs it runs. Kiln may be one of them.
const OUTER_SESSION: [&str; 2] = ["CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT"];

pub(super) fn launch_spec(
    config: &ClaudeAdapterConfig,
    input: &TerminalLaunch,
) -> Result<LaunchSpec> {
    let mut args = Vec::new();
    let mut push = |items: &[&str]| args.extend(items.iter().map(|item| (*item).to_owned()));
    match &input.native_thread {
        NativeThread::Start(id) => push(&["--session-id", id]),
        NativeThread::Resume(id) => push(&["--resume", id]),
    }
    if !input.model_selection.model.is_empty() {
        push(&["--model", &input.model_selection.model]);
    }
    if let Some(effort) = effort(&input.model_selection) {
        push(&["--effort", effort]);
    }
    let mode = permission_mode(input.runtime_policy);
    push(&["--permission-mode", mode]);
    let settings = settings(input);
    if !settings.is_empty() {
        let file = private_file(
            &input.private_dir,
            "settings.json",
            &Value::Object(settings).to_string(),
        )?;
        push(&["--settings", &file.to_string_lossy()]);
    }
    if let Some(text) = &input.append_system_prompt {
        // Claude appends an instance's own `--append-system-prompt` as well.
        let file = private_file(&input.private_dir, "system-prompt.txt", text)?;
        push(&["--append-system-prompt-file", &file.to_string_lossy()]);
    }
    args.extend(config.launch_args.iter().cloned());
    // After the instance's own arguments: Claude loads the servers of every `--mcp-config`, and
    // of two with the same name the last. The token is in the file, not in the arguments.
    if let Some(mcp) = &input.mcp {
        let file = private_file(&input.private_dir, "mcp.json", &mcp_config(mcp).to_string())?;
        args.extend(
            [
                "--allowedTools",
                T3_MCP_TOOL_WILDCARD,
                "--mcp-config",
                &file.to_string_lossy(),
            ]
            .map(str::to_owned),
        );
    }
    // After `--`: a prompt may begin with a dash, be the name of a subcommand, or follow an
    // option that takes any number of values.
    if let Some(prompt) = &input.first_prompt {
        args.extend(["--".to_owned(), prompt.clone()]);
    }
    Ok(LaunchSpec {
        program: config.binary_path.clone(),
        args,
        cwd: input.cwd.clone(),
        env: config.env.clone(),
        env_remove: OUTER_SESSION.map(str::to_owned).to_vec(),
        socket: None,
    })
}

/// Settings for this launch only; the user's own files are left alone.
fn settings(input: &TerminalLaunch) -> Map<String, Value> {
    let mut settings = Map::new();
    if !thinking_enabled(&input.model_selection) {
        settings.insert("alwaysThinkingEnabled".into(), json!(false));
    }
    settings
}

/// Writes a file only the user can read, for what must not show in the process arguments.
fn private_file(dir: &Path, name: &str, contents: &str) -> Result<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let path = dir.join(name);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .and_then(|mut file| file.write_all(contents.as_bytes()))
        .map_err(|error| ProviderError::Spawn(format!("{}: {error}", path.display())))?;
    Ok(path)
}
