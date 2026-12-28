//! Claude Code's own CLI, for a Terminal thread. This is the one place that says how it is
//! launched: its arguments, and the files that go with one launch.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::args::{T3_MCP_TOOL_WILDCARD, effort, mcp_config, permission_mode, thinking_enabled};
use super::{ClaudeAdapterConfig, hooks};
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
        // A Terminal thread is never made by a fork.
        NativeThread::Fork { .. } => {
            return Err(ProviderError::Unsupported {
                driver: "claudeAgent",
                operation: "fork_in_terminal",
            });
        }
    }
    if !input.model_selection.model.is_empty() {
        push(&["--model", &input.model_selection.model]);
    }
    if let Some(effort) = effort(&input.model_selection) {
        push(&["--effort", effort]);
    }
    let mode = permission_mode(input.runtime_policy);
    push(&["--permission-mode", mode]);
    let (launch_args, theirs) = take_settings(&config.launch_args, &input.cwd)?;
    let file = private_file(
        &input.private_dir,
        "settings.json",
        &Value::Object(settings(input, theirs)).to_string(),
    )?;
    push(&["--settings", &file.to_string_lossy()]);
    if let Some(text) = &input.append_system_prompt {
        // Claude appends an instance's own `--append-system-prompt` as well.
        let file = private_file(&input.private_dir, "system-prompt.txt", text)?;
        push(&["--append-system-prompt-file", &file.to_string_lossy()]);
    }
    args.extend(launch_args);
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
    let env = config
        .env
        .iter()
        .filter(|(name, _)| name != GO_ON_BY_ITSELF);
    Ok(LaunchSpec {
        program: config.binary_path.clone(),
        args,
        cwd: input.cwd.clone(),
        env: env.cloned().collect(),
        env_remove: OUTER_SESSION
            .into_iter()
            .chain([GO_ON_BY_ITSELF])
            .map(str::to_owned)
            .collect(),
        socket: None,
    })
}

/// Has Claude go on by itself with a turn that was cut off, and so run its last command again.
/// After a restart of Kiln that is for the user to say.
const GO_ON_BY_ITSELF: &str = "CLAUDE_CODE_RESUME_INTERRUPTED_TURN";

/// Settings for this launch only; the user's own files are left alone. `settings` are those the
/// instance's arguments name: Claude takes the last `--settings` alone, so theirs are joined with
/// Kiln's here. Their hooks run beside Kiln's.
fn settings(input: &TerminalLaunch, mut settings: Map<String, Value>) -> Map<String, Value> {
    if !thinking_enabled(&input.model_selection) {
        settings.insert("alwaysThinkingEnabled".into(), json!(false));
    }
    let hooks = settings.entry("hooks").or_insert_with(|| json!({}));
    if !hooks.is_object() {
        *hooks = json!({});
    }
    for (event, ours) in hooks::settings(&input.hooks, &input.private_dir) {
        match &mut hooks[&event] {
            Value::Array(theirs) => theirs.extend(ours.as_array().cloned().unwrap_or_default()),
            empty => *empty = ours,
        }
    }
    settings
}

/// Takes `--settings` out of the instance's arguments, and reads what the last one names (JSON,
/// or a file), as Claude would.
fn take_settings(args: &[String], cwd: &Path) -> Result<(Vec<String>, Map<String, Value>)> {
    const FLAG: &str = "--settings";
    let mut rest = Vec::new();
    let mut named = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            rest.push(arg.clone());
            rest.extend(args.cloned());
            break;
        }
        match arg.strip_prefix(FLAG) {
            Some("") => named = args.next().cloned(),
            Some(value) if value.starts_with('=') => named = Some(value[1..].to_owned()),
            _ => rest.push(arg.clone()),
        }
    }
    let Some(named) = named else {
        return Ok((rest, Map::new()));
    };
    let unusable = |why: String| {
        ProviderError::Spawn(format!(
            "The {FLAG} in this provider's launch arguments could not be used: {why}"
        ))
    };
    let text = if named.trim_start().starts_with('{') {
        named
    } else {
        std::fs::read_to_string(cwd.join(&named))
            .map_err(|error| unusable(format!("{named}: {error}")))?
    };
    let settings = serde_json::from_str(&text).map_err(|error| unusable(error.to_string()))?;
    Ok((rest, settings))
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
