use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::{
    models::ModelSelection,
    provider::InstanceConfig,
    transport::{LaunchSpec, Launcher as _, ProcessLauncher, Transport},
};

use super::{Request, json_object};

fn profile(config: &InstanceConfig) -> Option<PathBuf> {
    let env = |name| {
        config
            .env
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| PathBuf::from(value))
            .or_else(|| std::env::var_os(name).map(PathBuf::from))
    };
    env("GEMINI_HOME").or_else(|| env("HOME").map(|home| home.join(".gemini")))
}

pub fn available(config: &InstanceConfig) -> bool {
    profile(config).is_some_and(|profile| {
        [("hooks.json", "hooks"), ("mcp_config.json", "mcpServers")]
            .into_iter()
            .all(|(file, key)| {
                let path = profile.join("config").join(file);
                let meta = match path.metadata() {
                    Ok(meta) => meta,
                    Err(error) => return error.kind() == std::io::ErrorKind::NotFound,
                };
                if !meta.is_file() || meta.len() > 64_000 {
                    return false;
                }
                std::fs::read_to_string(path).is_ok_and(|text| {
                    text.trim().is_empty()
                        || serde_json::from_str::<Value>(&text).is_ok_and(|value| {
                            let settings = value.get(key).unwrap_or(&value);
                            settings.as_object().is_some_and(serde_json::Map::is_empty)
                        })
                })
            })
    })
}

pub(super) async fn generate(
    config: &InstanceConfig,
    model: &ModelSelection,
    request: &Request<'_>,
) -> Result<Value, String> {
    if !available(config) {
        return Err("Antigravity text generation is unavailable for profiles with global hooks or MCP configuration.".into());
    }
    let profile = profile(config).ok_or("Antigravity profile is unavailable.")?;
    let workspace = tempfile::tempdir().map_err(|error| error.to_string())?;
    let cwd = workspace
        .path()
        .canonicalize()
        .map_err(|error| error.to_string())?;
    // A unique app data directory keeps the title session out of the regular transcript index.
    let folder = format!("kiln-title-{}", uuid::Uuid::new_v4());
    let _cleanup = RemoveDirectory(profile.join(&folder));
    let mut args = vec![
        "acp".into(),
        "--gemini-dir".into(),
        profile.to_string_lossy().into_owned(),
        "--app-data-dir".into(),
        folder,
    ];
    // Profile and app-data arguments are controlled above.
    args.extend(
        config
            .launch_args
            .iter()
            .filter(|arg| matches!(arg.as_str(), "--debug" | "--verbose"))
            .cloned(),
    );
    let transport = ProcessLauncher::new(config.processes.clone())
        .launch(LaunchSpec {
            program: config.binary_path.clone().unwrap_or_else(|| "agy".into()),
            args,
            cwd: cwd.clone(),
            env: config.env.clone(),
            env_remove: vec![
                "T3_ACP_MCP_ENDPOINT".into(),
                "T3_ACP_MCP_AUTHORIZATION".into(),
            ],
            socket: None,
        })
        .await
        .map_err(|error| error.to_string())?;
    let mut acp = Acp {
        transport,
        next: 0,
        message: String::new(),
    };
    let initialized = acp.call("initialize", json!({
        "protocolVersion": 2, "clientInfo": {"name": "kiln", "version": env!("CARGO_PKG_VERSION")},
        "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
    })).await?.map_err(|error| error.to_string())?;
    crate::antigravity::check_version(initialized["agentInfo"]["version"].as_str())?;
    let created = acp
        .call("session/new", json!({"cwd": cwd, "mcpServers": []}))
        .await?
        .map_err(|error| error.to_string())?;
    let id = created["sessionId"]
        .as_str()
        .ok_or("Antigravity returned no session ID.")?;
    if !matches!(model.model.as_str(), "antigravity-default" | "default" | "") {
        if created["configOptions"]
            .as_array()
            .is_some_and(|options| options.iter().any(|option| option["id"] == "model"))
        {
            acp.call(
                "session/set_config_option",
                json!({"sessionId": id, "configId": "model", "value": model.model}),
            )
            .await?
            .map_err(|error| error.to_string())?;
        } else {
            acp.call(
                "session/set_model",
                json!({"sessionId": id, "modelId": model.model}),
            )
            .await?
            .map_err(|error| error.to_string())?;
        }
    }
    for option in &model.options {
        if option.id.to_ascii_lowercase().contains("think") || option.id == "reasoningEffort" {
            let _rejected = acp
                .call(
                    "session/set_config_option",
                    json!({
                        "sessionId": id, "configId": option.id, "value": option.value,
                    }),
                )
                .await?;
        }
    }
    let text = format!(
        "Use no tools and do not read or write files. Respond with only a JSON object matching this schema: {}\n\n{}",
        request.schema, request.prompt
    );
    acp.call(
        "session/prompt",
        json!({"sessionId": id, "prompt": [{"type": "text", "text": text}]}),
    )
    .await?
    .map_err(|error| error.to_string())?;
    drop(acp.transport);
    if !empty_workspace(&cwd, &cwd) {
        return Err("Antigravity wrote files during text generation.".into());
    }
    json_object(&acp.message)
}

struct RemoveDirectory(PathBuf);

impl Drop for RemoveDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn empty_workspace(root: &Path, path: &Path) -> bool {
    std::fs::read_dir(path).is_ok_and(|entries| {
        entries.into_iter().all(|entry| {
            entry.is_ok_and(|entry| {
                let path = entry.path();
                entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && path
                        .strip_prefix(root)
                        .ok()
                        .and_then(Path::to_str)
                        .is_some_and(|relative| {
                            matches!(
                                relative,
                                ".agents" | ".agents/skills" | ".gemini" | ".gemini/skills"
                            )
                        })
                    && empty_workspace(root, &path)
            })
        })
    })
}

struct Acp {
    transport: Transport,
    next: u64,
    message: String,
}

impl Acp {
    /// An RPC error can be ignored for a thinking level. Agent requests always abort the run.
    async fn call(&mut self, method: &str, params: Value) -> Result<Result<Value, Value>, String> {
        self.next += 1;
        self.transport
            .outbound
            .send(json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params}))
            .await
            .map_err(|_| "Antigravity disconnected.".to_owned())?;
        while let Some(frame) = self.transport.inbound.recv().await {
            if let Some(method) = frame["method"].as_str() {
                if let Some(id) = frame.get("id") {
                    let refusal = if method == "session/request_permission" {
                        json!({"result": {"outcome": {"outcome": "cancelled"}}})
                    } else {
                        json!({"error": {"code": -32601, "message": "Tools and user input are disabled for text generation."}})
                    };
                    let mut reply = refusal;
                    reply["id"] = id.clone();
                    reply["jsonrpc"] = json!("2.0");
                    let _ = self.transport.outbound.send(reply).await;
                    return Err(format!(
                        "Antigravity requested a tool or user input ({method})."
                    ));
                }
                let update = &frame["params"]["update"];
                match update["sessionUpdate"].as_str() {
                    Some("agent_message_chunk") => {
                        if let Some(text) = update["content"]["text"].as_str() {
                            self.message.push_str(text);
                        }
                    }
                    Some("tool_call" | "tool_call_update") => {
                        return Err(
                            "Antigravity attempted a tool call during text generation.".into()
                        );
                    }
                    _ => {}
                }
            } else if frame["id"] == self.next {
                return Ok(match frame.get("error") {
                    Some(error) => Err(error.clone()),
                    None => Ok(frame["result"].clone()),
                });
            }
        }
        Err(self
            .transport
            .diagnostics()
            .unwrap_or_else(|| "Antigravity disconnected.".into()))
    }
}
