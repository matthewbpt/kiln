use kiln_client::environment::{EnvironmentClient, MutationError};
use kiln_protocol::editor::{LaunchEditorInput, LauncherError};

use super::ClientBackend;
use crate::model::{Update, editor::EditorEffect};

impl ClientBackend {
    pub(super) fn open_editor(&self, effect: EditorEffect) {
        let local = self.local_client();
        let shared = self.shared.clone();
        self.shared.handle.spawn(async move {
            let result = match effect {
                EditorEffect::Local(input) => {
                    open_local(local.as_deref(), input).await.map(|()| None)
                }
                EditorEffect::Remote {
                    environment_id,
                    editor,
                    url,
                } => {
                    let label = editor.supported().map_or("editor", |editor| editor.label);
                    open_remote(&url, label)
                        .await
                        .map(|()| Some(environment_id))
                }
            };
            shared.broadcast(Update::EditorOpened { result });
        });
    }
}

async fn open_local(
    client: Option<&EnvironmentClient>,
    input: LaunchEditorInput,
) -> Result<(), String> {
    let path = input
        .cwd
        .strip_prefix("~/")
        .and_then(|path| std::env::home_dir().map(|home| home.join(path.trim_start_matches('/'))))
        .unwrap_or_else(|| std::path::PathBuf::from(&input.cwd));
    match tokio::fs::metadata(path).await {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err("The thread folder is no longer a directory".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err("Folder no longer exists".into());
        }
        Err(error) => return Err(format!("Couldn't check the folder: {error}")),
    }
    let client = client.ok_or("Not connected to the local environment")?;
    client
        .call("shell.openInEditor", serde_json::json!(input))
        .await
        .map(|_| ())
        .map_err(|error| editor_error(&error))
}

async fn open_remote(url: &str, label: &str) -> Result<(), String> {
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
        Ok(())
    } else {
        Err(format!("Couldn't open {label}"))
    }
}

fn editor_error(error: &MutationError) -> String {
    if let MutationError::Rejected { error, .. } = error {
        if let Some(message) = error["message"].as_str() {
            return message.to_owned();
        }
        // Effect encodes the fields of tagged errors. Their message getters run on the client.
        if let Ok(error) = serde_json::from_value::<LauncherError>(error.clone()) {
            return error.to_string();
        }
    }
    error.to_string()
}
