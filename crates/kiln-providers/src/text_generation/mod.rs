//! One-shot structured text generation with the chosen provider instance.

mod antigravity;

use std::{
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt as _, process::Command};

use crate::process::Supervisor;
use crate::{
    models::{ModelSelection, ProviderModel},
    provider::{InstanceConfig, driver_kind},
};

pub use antigravity::available as antigravity_available;

#[derive(Debug)]
pub struct Image {
    pub path: PathBuf,
    pub mime_type: String,
}

#[derive(Debug)]
pub struct Request<'a> {
    pub cwd: &'a Path,
    pub kiln_home: &'a Path,
    pub prompt: &'a str,
    pub schema: &'a Value,
    pub images: &'a [Image],
    /// What Codex records the run as: `thread_title` or `branch_name`.
    pub thread_source: &'a str,
}

pub struct Provider<'a> {
    pub driver: &'a str,
    pub config: &'a InstanceConfig,
    pub version: Option<&'a str>,
    pub models: &'a [ProviderModel],
}

pub const TIMEOUT: Duration = Duration::from_secs(180);

pub async fn generate(
    provider: Provider<'_>,
    selection: &ModelSelection,
    request: &Request<'_>,
    timeout: Duration,
) -> Result<Value, String> {
    let run = async {
        match provider.driver {
            driver_kind::CLAUDE_AGENT => claude(provider.config, selection, request).await,
            driver_kind::CODEX => codex(provider, selection, request).await,
            driver_kind::ANTIGRAVITY => {
                antigravity::generate(provider.config, selection, request).await
            }
            _ => Err("This provider cannot generate text.".into()),
        }
    };
    tokio::time::timeout(timeout, run)
        .await
        .map_err(|_| "Text generation timed out.".to_owned())?
}

fn process(config: &InstanceConfig, binary: &str, cwd: &Path) -> Command {
    let mut command = Command::new(
        config
            .binary_path
            .as_deref()
            .unwrap_or_else(|| Path::new(binary)),
    );
    command
        .current_dir(cwd)
        .envs(config.env.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

async fn output(
    processes: &Supervisor,
    mut command: Command,
    input: &str,
) -> Result<Output, String> {
    let mut process = processes
        .spawn(&mut command)
        .map_err(|error| error.to_string())?;
    let mut stdin = process.child().stdin.take().expect("piped stdin");
    let (result, written) = tokio::join!(process.wait_with_output(), async move {
        stdin.write_all(input.as_bytes()).await?;
        stdin.shutdown().await
    });
    let result = result.map_err(|error| error.to_string())?;
    if result.status.success() {
        written.map_err(|error| error.to_string())?;
        Ok(result)
    } else {
        let detail = String::from_utf8_lossy(&result.stderr);
        let stdout = String::from_utf8_lossy(&result.stdout);
        let detail = if detail.trim().is_empty() {
            stdout.trim()
        } else {
            detail.trim()
        };
        Err(format!("Provider exited with {}. {detail}", result.status))
    }
}

async fn claude(
    config: &InstanceConfig,
    model: &ModelSelection,
    request: &Request<'_>,
) -> Result<Value, String> {
    let cwd = request.kiln_home.join("thread-title-generation");
    tokio::fs::create_dir_all(&cwd)
        .await
        .map_err(|error| error.to_string())?;
    let mut blocks = vec![json!({"type": "text", "text": request.prompt})];
    for image in request.images {
        if let Ok(bytes) = tokio::fs::read(&image.path).await {
            blocks.push(json!({"type": "image", "source": {
                "type": "base64", "media_type": image.mime_type, "data": STANDARD.encode(bytes),
            }}));
        }
    }
    let stream = format!(
        "{}\n",
        json!({
            "type": "user", "message": {"role": "user", "content": blocks},
        })
    );
    let mut persistence_flag = true;
    let mut images = blocks.len() > 1;
    loop {
        let mut command = process(config, "claude", &cwd);
        command
            .env_remove("CLAUDECODE")
            .env_remove("CLAUDE_CODE_ENTRYPOINT");
        command.arg("-p");
        // These launch options configure the account and API protocol without enabling project
        // tools or allowing another setting to override the one-shot restrictions.
        let launch = &config.launch_args;
        for pair in launch.windows(2) {
            if matches!(pair[0].as_str(), "--betas" | "--fallback-model")
                && !pair[1].starts_with('-')
            {
                command.args(pair);
            }
        }
        if images {
            command.args([
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
            ]);
        } else {
            command.args(["--output-format", "json"]);
        }
        command
            .arg("--json-schema")
            .arg(request.schema.to_string())
            .args([
                "--model",
                &model.model,
                "--tools",
                "",
                "--disable-slash-commands",
                "--strict-mcp-config",
                "--mcp-config",
                "{\"mcpServers\":{}}",
                "--permission-mode",
                "dontAsk",
                "--settings",
                "{\"disableAllHooks\":true}",
            ]);
        if let Some(effort) = crate::claude::args::effort(model) {
            command.args(["--effort", effort]);
        }
        if persistence_flag {
            command.arg("--no-session-persistence");
        }
        let result = output(
            &config.processes,
            command,
            if images { &stream } else { request.prompt },
        )
        .await
        .and_then(|output| claude_answer(&String::from_utf8_lossy(&output.stdout)));
        match result {
            Err(error)
                if persistence_flag
                    && error.contains("--no-session-persistence")
                    && ["unknown", "unrecognized", "unexpected"]
                        .iter()
                        .any(|word| error.contains(word)) =>
            {
                persistence_flag = false;
            }
            Err(_) if images => images = false,
            result => return result,
        }
    }
}

fn claude_answer(text: &str) -> Result<Value, String> {
    let frames = match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(frames)) => frames,
        Ok(frame) => vec![frame],
        Err(_) => text
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect(),
    };
    let frame = frames
        .iter()
        .rev()
        .find(|frame| frame["type"] == "result")
        .ok_or("Claude returned no result.")?;
    if let Some(answer) = frame
        .get("structured_output")
        .filter(|value| value.is_object())
    {
        return Ok(answer.clone());
    }
    if let Some(detail) = frame["result"]
        .as_str()
        .filter(|detail| !detail.trim().is_empty())
    {
        if frame["is_error"] == true {
            return Err(detail.into());
        }
        return json_object(detail);
    }
    Err("Claude returned invalid structured output.".into())
}

const CODEX_FEATURES: &[&str] = &[
    "apps",
    "connectors",
    "plugins",
    "hooks",
    "codex_hooks",
    "shell_tool",
    "unified_exec",
];

fn codex_args(args: &[String], exec: bool) -> Vec<String> {
    let mut filtered = Vec::new();
    let mut args = args.iter().peekable();
    while let Some(arg) = args.next() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(flag, value)| (flag, Some(value)));
        if exec && matches!(flag, "--strict-config" | "--oss") && inline.is_none() {
            filtered.push(arg.clone());
            continue;
        }
        if !(matches!(
            flag,
            "-c" | "--config" | "-p" | "--profile" | "--enable" | "--disable"
        ) || exec && flag == "--local-provider")
        {
            continue;
        }
        let value = inline.or_else(|| {
            args.next_if(|next| !next.starts_with('-'))
                .map(String::as_str)
        });
        if let Some(value) = value
            && !(flag == "--enable" && CODEX_FEATURES.contains(&value))
        {
            filtered.extend([flag.to_owned(), value.to_owned()]);
        }
    }
    for feature in CODEX_FEATURES {
        filtered.extend(["--config".into(), format!("features.{feature}=false")]);
    }
    filtered
}

async fn codex(
    provider: Provider<'_>,
    selection: &ModelSelection,
    request: &Request<'_>,
) -> Result<Value, String> {
    let config = provider.config;
    let mut list = process(config, "codex", request.cwd);
    list.args(codex_args(&config.launch_args, false))
        .args(["mcp", "list", "--json"]);
    let list = tokio::time::timeout(Duration::from_secs(10), output(&config.processes, list, ""))
        .await
        .map_err(|_| "Timed out listing Codex MCP servers.".to_owned())?
        .map_err(|error| format!("Could not list Codex MCP servers. {error}"))?;
    #[derive(serde::Deserialize)]
    struct McpServer {
        name: String,
    }
    let servers: Vec<McpServer> = serde_json::from_slice(&list.stdout)
        .map_err(|error| format!("Could not read Codex MCP servers. {error}"))?;
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let schema = temp.path().join("schema.json");
    let answer = temp.path().join("answer.json");
    tokio::fs::write(&schema, request.schema.to_string())
        .await
        .map_err(|error| error.to_string())?;
    let mut command = process(config, "codex", request.cwd);
    let args = codex_args(&config.launch_args, true);
    let servers = servers
        .into_iter()
        .map(|server| server.name)
        .collect::<Vec<_>>();
    let table = (!servers.is_empty()).then(|| {
        format!(
            "mcp_servers={{{}}}",
            servers
                .iter()
                .map(|name| format!("{}={{enabled=false}}", json!(name)))
                .collect::<Vec<_>>()
                .join(",")
        )
    });
    command.args(["-c", "approval_policy=\"never\"", "exec"]);
    if let Some(table) = &table {
        command.args(["--config", table]);
    }
    command.args(&args).args([
        "--config",
        "approval_policy=\"never\"",
        "--config",
        "web_search=\"disabled\"",
    ]);
    if args
        .iter()
        .any(|arg| arg.trim_start().starts_with("mcp_servers"))
        && let Some(table) = &table
    {
        command.args(["--config", table]);
    }
    for name in servers.iter().filter(|name| {
        name.chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
    }) {
        command.args(["--config", &format!("mcp_servers.{name}.enabled=false")]);
    }
    let (slug, effort) = codex_model(provider.models, selection);
    command
        .args([
            "--ephemeral",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "--model",
            slug,
        ])
        .args([
            "--config",
            &format!("model_reasoning_effort={}", json!(effort)),
        ])
        .arg("--output-schema")
        .arg(&schema)
        .arg("--output-last-message")
        .arg(&answer);
    if provider
        .version
        .and_then(codex_version)
        .is_some_and(|version| version >= (0, 150))
    {
        command.args(["--thread-source", request.thread_source]);
    }
    for image in request.images {
        command.arg("--image").arg(&image.path);
    }
    command.arg("-");
    output(&config.processes, command, request.prompt).await?;
    let text = tokio::fs::read_to_string(answer)
        .await
        .map_err(|error| format!("Could not read Codex answer. {error}"))?;
    json_object(&text)
}

fn codex_model<'a>(
    models: &'a [ProviderModel],
    selection: &'a ModelSelection,
) -> (&'a str, &'a str) {
    fn family(slug: &str) -> &str {
        slug.strip_prefix("openai.")
            .filter(|slug| slug.starts_with("gpt-"))
            .unwrap_or(slug)
    }
    let chosen = models
        .iter()
        .find(|model| model.slug == selection.model)
        .or_else(|| {
            models
                .iter()
                .find(|model| family(&model.slug) == family(&selection.model))
        })
        .or_else(|| models.iter().find(|model| model.is_default == Some(true)))
        .or_else(|| models.iter().find(|model| model.is_legacy != Some(true)))
        .or_else(|| models.first());
    let slug = chosen.map_or(selection.model.as_str(), |model| model.slug.as_str());
    let effort = if slug == selection.model {
        selection.text_option("reasoningEffort")
    } else {
        None
    }
    .unwrap_or("low");
    (slug, effort)
}

fn codex_version(version: &str) -> Option<(u32, u32)> {
    let mut parts = version
        .split_whitespace()
        .last()?
        .trim_start_matches('v')
        .split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

fn json_object(text: &str) -> Result<Value, String> {
    let mut object = None;
    for (index, _) in text.match_indices('{') {
        let mut values = serde_json::Deserializer::from_str(&text[index..]).into_iter::<Value>();
        if let Some(Ok(value)) = values.next() {
            object = Some(value);
            break;
        }
    }
    object.ok_or_else(|| "The provider returned no JSON object.".into())
}

#[cfg(all(test, unix))]
mod tests;
