//! Attachments a person adds to a message: what they are, whether the server takes them, and
//! the upload and fetch calls (spec: `fa800c2:docs/reference/attachments.md`).
//!
//! Sending is two steps, as in T3: [`EnvironmentClient::upload_attachment`] puts the bytes on
//! the server (`attachments.createUploadUrl`, then `POST` to the signed URL) and returns the
//! `ChatAttachment` to name in `message.dispatch` / `initialMessage`.

use std::sync::Arc;

use kiln_protocol::ids::ChatAttachmentId;
use kiln_protocol::orchestration::ChatAttachment;
use serde_json::{Value, json};

use crate::environment::{EnvironmentClient, MutationError};

pub const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
/// Per message (`PROVIDER_SEND_TURN_MAX_ATTACHMENTS`).
pub const MAX_ATTACHMENTS: usize = 100;
const MAX_TOTAL_IMAGE_BYTES: u64 = 80 * 1024 * 1024;

/// A file waiting to be sent.
#[derive(Debug, Clone, PartialEq)]
pub struct OutgoingAttachment {
    pub name: String,
    pub mime_type: String,
    pub bytes: Arc<[u8]>,
}

/// How the composer treats a file (`classifyComposerAttachmentFile`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Classified {
    /// Sent to the provider as an image; carries the MIME type to upload with.
    Image(String),
    /// Saved on the server; the agent is told where.
    File(String),
    /// An image type no provider takes (BMP, TIFF, …).
    Unsupported,
}

const SUPPORTED_IMAGES: [&str; 4] = ["image/gif", "image/jpeg", "image/png", "image/webp"];

fn image_mime_from_name(name: &str) -> Option<&'static str> {
    match name.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
        "gif" => Some("image/gif"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// The type a file of this name is usually sent as, for sources that give none (a dropped path).
pub fn guess_mime(name: &str) -> &'static str {
    let Some((_, extension)) = name.rsplit_once('.') else {
        return "application/octet-stream";
    };
    match extension.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "pdf" => "application/pdf",
        "txt" | "log" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "xml" => "application/xml",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

pub fn classify(name: &str, mime_type: &str) -> Classified {
    let mime = mime_type.trim().to_ascii_lowercase();
    if mime == "image/svg+xml" || name.to_ascii_lowercase().ends_with(".svg") {
        return Classified::File("image/svg+xml".into());
    }
    if (mime.is_empty() || mime == "application/octet-stream")
        && let Some(inferred) = image_mime_from_name(name)
    {
        return Classified::Image(inferred.into());
    }
    if SUPPORTED_IMAGES.contains(&mime.as_str()) {
        return Classified::Image(mime);
    }
    if mime.starts_with("image/") {
        return Classified::Unsupported;
    }
    Classified::File(if mime.is_empty() {
        "application/octet-stream".into()
    } else {
        mime
    })
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum AttachmentError {
    #[error("{0}")]
    Refused(String),
    #[error(transparent)]
    Request(#[from] MutationError),
    #[error("{0}")]
    Http(String),
    /// A file past the size the caller will take (its size, from the server's `Content-Length`).
    #[error("{0} bytes is too large to preview")]
    TooLarge(u64),
}

fn megabytes(bytes: u64) -> String {
    format!("{} MB", bytes / (1024 * 1024))
}

/// Whether a file may be attached, before any bytes are read or sent.
pub fn check(name: &str, mime_type: &str, size: u64) -> Result<Classified, String> {
    let classified = classify(name, mime_type);
    match &classified {
        Classified::Unsupported => Err(format!("'{name}' is an image type that cannot be sent.")),
        _ if size == 0 => Err(format!("'{name}' is empty.")),
        Classified::Image(_) if size > MAX_IMAGE_BYTES => Err(format!(
            "'{name}' exceeds the {} image limit.",
            megabytes(MAX_IMAGE_BYTES)
        )),
        Classified::File(_) if size > MAX_FILE_BYTES => Err(format!(
            "'{name}' exceeds the {} attachment limit.",
            megabytes(MAX_FILE_BYTES)
        )),
        _ => Ok(classified),
    }
}

/// Whether one more attachment fits in the message (count and total image bytes).
pub fn fits(existing: &[(Classified, u64)], next: &(Classified, u64)) -> Result<(), String> {
    if existing.len() + 1 > MAX_ATTACHMENTS {
        return Err(format!(
            "You can attach up to {MAX_ATTACHMENTS} files per message."
        ));
    }
    let images: u64 = existing
        .iter()
        .chain([next])
        .filter(|(kind, _)| matches!(kind, Classified::Image(_)))
        .map(|(_, size)| size)
        .sum();
    if images > MAX_TOTAL_IMAGE_BYTES {
        return Err("Images can total up to 80 MB per message.".into());
    }
    Ok(())
}

impl EnvironmentClient {
    /// Uploads one attachment and returns it as a message names it (a `pending-…` id the server
    /// moves into the thread when the message is sent).
    pub async fn upload_attachment(
        &self,
        upload: &OutgoingAttachment,
    ) -> Result<ChatAttachment, AttachmentError> {
        let size = upload.bytes.len() as u64;
        let (kind, mime) =
            match check(&upload.name, &upload.mime_type, size).map_err(AttachmentError::Refused)? {
                Classified::Image(mime) => ("image", mime),
                Classified::File(mime) => ("file", mime),
                Classified::Unsupported => unreachable!("check refuses them"),
            };
        let minted = self
            .call(
                "attachments.createUploadUrl",
                json!({"type": kind, "name": upload.name, "mimeType": mime, "sizeBytes": size}),
            )
            .await?;
        let id = minted["attachmentId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let relative = minted["relativeUrl"].as_str().unwrap_or_default();
        let url = join(&self.record().base_url, relative);
        let response = self
            .http
            .post(url)
            .header("content-type", &mime)
            .body(upload.bytes.to_vec())
            .send()
            .await
            .map_err(|e| AttachmentError::Http(e.to_string()))?;
        if !response.status().is_success() {
            let _ = self
                .call("attachments.delete", json!({"attachmentId": id}))
                .await;
            let status = response.status();
            let detail = response.text().await.unwrap_or_default();
            return Err(AttachmentError::Http(format!(
                "Upload rejected ({status}) {detail}"
            )));
        }
        Ok(ChatAttachment {
            kind: kind.to_owned(),
            id: ChatAttachmentId::new(id),
            name: upload.name.clone(),
            mime_type: mime,
            size_bytes: size,
            source: None,
        })
    }

    /// Drops a pending upload that will not be sent. Failures do not matter: the server sweeps
    /// old uploads itself.
    pub async fn discard_attachment(&self, attachment: &ChatAttachment) {
        let _ = self
            .call(
                "attachments.delete",
                json!({"attachmentId": attachment.id.as_str()}),
            )
            .await;
    }

    /// The bytes of a stored attachment, through a signed asset URL.
    pub async fn fetch_attachment(
        &self,
        attachment: &ChatAttachment,
    ) -> Result<Vec<u8>, AttachmentError> {
        self.fetch_asset(
            json!({"_tag": "attachment",
                "attachmentId": attachment.id.as_str(), "disposition": "inline"}),
            None,
        )
        .await
    }

    /// The bytes of an image in a thread's workspace (`path` relative to it), through a signed
    /// asset URL as T3's file viewer fetches them. A file larger than `max_bytes` is not read:
    /// the error is [`AttachmentError::TooLarge`].
    pub async fn fetch_workspace_image(
        &self,
        thread_id: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>, AttachmentError> {
        self.fetch_asset(
            json!({"_tag": "workspace-file", "threadId": thread_id, "path": path}),
            Some(max_bytes),
        )
        .await
    }

    /// The bytes of an image a message names by path (`media-file`: an absolute path, or one
    /// relative to the thread's folder), through a signed asset URL as T3's chat view fetches
    /// it. A file larger than `max_bytes` is not read.
    pub async fn fetch_media_image(
        &self,
        thread_id: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>, AttachmentError> {
        self.fetch_asset(
            json!({"_tag": "media-file", "threadId": thread_id, "path": path}),
            Some(max_bytes),
        )
        .await
    }

    /// The page `html_render` published (an `-html` attachment), as T3's `HtmlRenderFrame` asks
    /// for it: inline, `text/html`, named for its title.
    pub async fn fetch_html_render(
        &self,
        attachment_id: &str,
        file_name: &str,
    ) -> Result<Vec<u8>, AttachmentError> {
        self.fetch_asset(html_render_resource(attachment_id, file_name), None)
            .await
    }

    /// A signed URL that serves that page (sandboxed), for a browser to open.
    pub async fn html_render_url(
        &self,
        attachment_id: &str,
        file_name: &str,
    ) -> Result<String, AttachmentError> {
        let asset: Value = self
            .call(
                "assets.createUrl",
                json!({"resource": html_render_resource(attachment_id, file_name)}),
            )
            .await
            .map_err(asset_error)?;
        Ok(join(
            &self.record().base_url,
            asset["relativeUrl"].as_str().unwrap_or_default(),
        ))
    }

    async fn fetch_asset(
        &self,
        resource: Value,
        max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, AttachmentError> {
        let asset: Value = self
            .call("assets.createUrl", json!({"resource": resource}))
            .await
            .map_err(asset_error)?;
        let relative = asset["relativeUrl"].as_str().unwrap_or_default();
        let response = self
            .http
            .get(join(&self.record().base_url, relative))
            .send()
            .await
            .map_err(|e| AttachmentError::Http(e.to_string()))?;
        if !response.status().is_success() {
            return Err(AttachmentError::Http(format!(
                "The server answered {}",
                response.status()
            )));
        }
        if let (Some(max), Some(size)) = (max_bytes, response.content_length())
            && size > max
        {
            return Err(AttachmentError::TooLarge(size));
        }
        response
            .bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| AttachmentError::Http(e.to_string()))
    }
}

fn html_render_resource(attachment_id: &str, file_name: &str) -> Value {
    json!({"_tag": "attachment", "attachmentId": attachment_id, "fileName": file_name,
        "mimeType": "text/html", "disposition": "inline"})
}

/// An `assets.createUrl` refusal, in the words T3 gives each error (the `message` of the
/// `Asset…Error` classes in `packages/contracts/src/assets.ts`).
fn asset_error(error: MutationError) -> AttachmentError {
    let MutationError::Rejected { error: body, .. } = &error else {
        return AttachmentError::Request(error);
    };
    let message = match body["_tag"].as_str() {
        Some("AssetWorkspaceContextNotFoundError") => "Workspace context was not found.",
        Some("AssetWorkspaceContextResolutionError") => "Failed to resolve workspace context.",
        Some("AssetWorkspaceRootNormalizationError") => "Failed to normalize the workspace root.",
        Some("AssetWorkspacePathValidationError") => {
            "Workspace file path must be relative to the project root."
        }
        Some("AssetPreviewTypeValidationError") => {
            "Only browser documents and images can be previewed."
        }
        Some("AssetWorkspaceAssetInspectionError") => "Failed to inspect the workspace asset.",
        Some("AssetWorkspaceAssetNotFoundError") => "Workspace asset was not found.",
        Some("AssetWorkspaceResolutionError") => "Failed to resolve workspace.",
        Some("AssetAttachmentNotFoundError") => "Attachment was not found.",
        _ => return AttachmentError::Request(error),
    };
    AttachmentError::Refused(message.to_owned())
}

fn join(base: &str, relative: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        relative.trim_start_matches('/')
    )
}
