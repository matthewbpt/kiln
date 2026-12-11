//! Importing another T3 installation's threads and settings (ticket IMP1, spec:
//! `docs/reference/import.md`).
//!
//! The wizard (in the app) reads a source (a local install's files, or a remote environment's
//! RPCs) and writes into this server through the `import.*` RPCs registered here.

mod apply;
pub mod local;
mod prepare;
pub mod sessions;
pub mod settings;
pub(crate) mod transcript;

use kiln_protocol::auth::AuthScope;
use kiln_protocol::import::{ApplyThreadInput, PutAttachmentInput};
use serde_json::json;

use crate::orchestrator::Orchestrator;
use crate::rpc::{Registry, RpcError};

pub(crate) fn register(
    registry: &mut Registry,
    orchestrator: &Orchestrator,
    sessions: Option<sessions::SessionEnv>,
) {
    sessions::register(registry, orchestrator, sessions);
    let o = orchestrator.clone();
    registry.register_unary(
        "import.applyThread",
        AuthScope::OrchestrationOperate,
        move |_, input: ApplyThreadInput| {
            let o = o.clone();
            async move {
                let thread_id = input.projection.thread.id.clone();
                o.import_thread(input).await.map_err(|error| {
                    RpcError::Fail(json!({
                        "_tag": "ImportError",
                        "threadId": thread_id,
                        "message": error.to_string(),
                    }))
                })
            }
        },
    );

    // An attachment keeps the id its message names; the bytes go where this server looks.
    let o = orchestrator.clone();
    registry.register_unary(
        "import.putAttachment",
        AuthScope::OrchestrationOperate,
        move |_, input: PutAttachmentInput| {
            let o = o.clone();
            async move {
                put_attachment(&o, input).await.map_err(|message| {
                    RpcError::Fail(json!({"_tag": "ImportError", "message": message}))
                })
            }
        },
    );
}

/// The largest attachment T3 itself takes (`chatAttachment.ts`).
const MAX_ATTACHMENT_BYTES: usize = 50 * 1024 * 1024;

async fn put_attachment(o: &Orchestrator, input: PutAttachmentInput) -> Result<bool, String> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(input.data_base64)
        .map_err(|e| format!("The attachment's bytes are not base64: {e}"))?;
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err(format!("{} is larger than 50 MiB.", input.attachment.name));
    }
    let store = &o.inner.attachments;
    let path = store
        .resolve_path(&input.attachment)
        .ok_or_else(|| format!("{} is not a storable attachment.", input.attachment.id))?;
    tokio::task::spawn_blocking(move || -> Result<bool, String> {
        if std::fs::metadata(&path).is_ok_and(|m| m.len() == bytes.len() as u64) {
            return Ok(false);
        }
        let parent = path.parent().ok_or("no attachments folder")?;
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let part = path.with_extension("import-part");
        std::fs::write(&part, &bytes).map_err(|e| e.to_string())?;
        std::fs::rename(&part, &path).map_err(|e| e.to_string())?;
        Ok(true)
    })
    .await
    .map_err(|e| e.to_string())?
}
