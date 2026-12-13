use kiln_client::environment::MutationError;

use super::ClientBackend;
use crate::model::{Update, editor::EditorEffect};

impl ClientBackend {
    pub(super) fn open_editor(&self, effect: EditorEffect) {
        let local = self.local_client();
        let shared = self.shared.clone();
        self.shared.handle.spawn(async move {
            let result = match effect {
                EditorEffect::Local(input) => {
                    let path = std::path::Path::new(&input.cwd);
                    match tokio::fs::metadata(path).await {
                        Ok(metadata) if metadata.is_dir() => {
                            if let Some(client) = local {
                                client
                                    .call("shell.openInEditor", serde_json::json!(input))
                                    .await
                                    .map(|_| None)
                                    .map_err(|error| editor_error(&error))
                            } else {
                                Err("Not connected to the local environment".into())
                            }
                        }
                        Ok(_) => Err("Folder no longer exists".into()),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            Err("Folder no longer exists".into())
                        }
                        Err(error) => Err(format!("Couldn't check the folder: {error}")),
                    }
                }
                EditorEffect::Remote {
                    environment_id,
                    editor,
                    url,
                } => {
                    let opener = if cfg!(target_os = "macos") {
                        "open"
                    } else {
                        "xdg-open"
                    };
                    let status = tokio::process::Command::new(opener)
                        .arg(url)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                        .await;
                    if status.is_ok_and(|status| status.success()) {
                        Ok(Some(environment_id))
                    } else {
                        let label = editor.supported().map_or("editor", |editor| editor.label);
                        Err(format!("Couldn't open {label}"))
                    }
                }
            };
            shared.broadcast(Update::EditorOpened { result });
        });
    }
}

fn editor_error(error: &MutationError) -> String {
    if let MutationError::Rejected { error, message } = error {
        match error["_tag"].as_str() {
            Some("ExternalLauncherCommandNotFoundError") => {
                let command = error["command"].as_str().unwrap_or_default();
                return format!("Editor command not found: {command}");
            }
            Some("ExternalLauncherUnsupportedEditorError") => {
                let editor = error["editor"].as_str().unwrap_or_default();
                return format!("Unsupported editor: {editor}");
            }
            Some("ExternalLauncherEditorSpawnError") => {
                let target = error["target"].as_str().unwrap_or_default();
                let editor = error["editor"].as_str().unwrap_or_default();
                let command = error["command"].as_str().unwrap_or_default();
                let args: Vec<_> = error["args"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|arg| arg.as_str())
                    .collect();
                let invocation = std::iter::once(command)
                    .chain(args)
                    .collect::<Vec<_>>()
                    .join(" ");
                return format!("Failed to launch '{target}' in {editor} with '{invocation}'");
            }
            _ => return message.clone(),
        }
    }
    error.to_string()
}
