//! Chat attachments: uploads, signed asset URLs and the claim that moves an upload into a thread.
//! The behaviour follows T3's `attachmentStore.ts`, `assets/AttachmentUpload.ts` and
//! `orchestration-v2/AttachmentClaims.ts` (see `fa800c2:docs/reference/attachments.md`).
//!
//! A client asks `attachments.createUploadUrl` for a slot (a `pending-…` id and a signed URL),
//! POSTs the bytes there, then names the id in `message.dispatch`. Dispatch *claims* the pending
//! upload: the bytes are copied to a file named for the thread, and the message keeps that id.
//! `assets.createUrl` turns an id into a signed `GET /api/assets/…` URL for thumbnails.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::StreamExt;
use hmac::{Hmac, Mac};
use kiln_protocol::auth::AuthScope;
use kiln_protocol::ids::ChatAttachmentId;
use kiln_protocol::orchestration::ChatAttachment;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::io::AsyncWriteExt;

use crate::rpc::{Registry, RpcError};

pub const PROVIDER_SEND_TURN_MAX_ATTACHMENTS: usize = 100;
pub const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
const MAX_TOTAL_IMAGE_BYTES: u64 = 80 * 1024 * 1024;
/// Image types a provider is sent as images (`PROVIDER_SEND_TURN_SUPPORTED_IMAGE_MIME_TYPES`).
pub const SUPPORTED_IMAGE_MIME_TYPES: [&str; 4] =
    ["image/gif", "image/jpeg", "image/png", "image/webp"];
const UPLOAD_URL_TTL_MS: u64 = 10 * 60_000;
const ASSET_URL_TTL_MS: u64 = 50 * 60_000;
const PENDING_MAX_AGE_MS: u64 = 24 * 60 * 60_000;
const PARTIAL_MAX_AGE_MS: u64 = 60 * 60_000;
const PENDING_SEGMENT: &str = "pending";
const UPLOAD_ROUTE_PREFIX: &str = "/api/attachments/upload";
const ASSET_ROUTE_PREFIX: &str = "/api/assets";
const SIGNING_SECRET_NAME: &str = "asset-access-signing-key";
/// How T3 serves an HTML attachment inline: scripts run, but in an opaque origin.
const HTML_CONTENT_SECURITY_POLICY: &str =
    "sandbox allow-scripts allow-forms allow-popups allow-downloads";

pub fn is_supported_image_mime(mime_type: &str) -> bool {
    SUPPORTED_IMAGE_MIME_TYPES.contains(&mime_type.to_ascii_lowercase().as_str())
}

/// The attachments directory plus the key that signs upload and asset URLs.
#[derive(Clone)]
pub struct AttachmentStore {
    dir: PathBuf,
    secret: Vec<u8>,
}

/// A slot for one upload: what `attachments.createUploadUrl` returns.
#[derive(Debug, Clone, PartialEq)]
pub struct UploadSlot {
    pub attachment_id: String,
    pub relative_url: String,
    pub expires_at: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadRequest {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    name: String,
    mime_type: String,
    size_bytes: u64,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct UploadClaims {
    version: u8,
    kind: String,
    #[serde(rename = "type", default = "image_type")]
    attachment_type: String,
    attachment_id: String,
    name: String,
    mime_type: String,
    size_bytes: u64,
    expires_at: u64,
}

fn image_type() -> String {
    "image".into()
}

/// Everything an asset URL says about the file it serves.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedAsset {
    pub path: PathBuf,
    pub download: bool,
    pub file_name: Option<String>,
    pub mime_type: Option<String>,
    /// The response type, when the claims fix it (a workspace file's, from its extension).
    pub content_type: Option<&'static str>,
    pub content_security_policy: Option<&'static str>,
}

/// The files a claim copied, to remove again if the message is not accepted.
#[derive(Debug, Default)]
pub struct Claimed {
    pub attachments: Vec<ChatAttachment>,
    pub paths: Vec<PathBuf>,
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl AttachmentStore {
    pub fn new(dir: PathBuf, secret: Vec<u8>) -> Self {
        Self { dir, secret }
    }

    pub(crate) fn signing_secret_name() -> &'static str {
        SIGNING_SECRET_NAME
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Stores a file the server made for a thread (`createAttachmentId(threadId, extension)`):
    /// `<thread segment>-<uuid>-<extension>`, kept as `<id>.<extension>`. Returns its id.
    pub fn save_thread_file(
        &self,
        thread_id: &str,
        extension: &str,
        bytes: &[u8],
    ) -> Option<String> {
        let segment = thread_segment(thread_id)?;
        let suffix = id_suffix(Some(extension));
        let id = format!("{segment}-{}{suffix}", uuid::Uuid::new_v4());
        let extension = suffix.trim_start_matches('-');
        std::fs::create_dir_all(&self.dir).ok()?;
        let path = self.dir.join(format!("{id}.{extension}"));
        let part = self.dir.join(format!("{id}.{extension}.part"));
        let written = std::fs::write(&part, bytes).and_then(|()| std::fs::rename(&part, &path));
        if written.is_err() {
            let _ = std::fs::remove_file(&part);
            return None;
        }
        Some(id)
    }

    // ---- signing ---------------------------------------------------------------------

    fn sign(&self, payload: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.secret).expect("any key length");
        mac.update(payload.as_bytes());
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    }

    pub(crate) fn token(&self, claims: &impl serde::Serialize) -> String {
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap_or_default());
        format!("{payload}.{}", self.sign(&payload))
    }

    fn verified<T: serde::de::DeserializeOwned>(&self, token: &str) -> Option<T> {
        let mut parts = token.split('.');
        let (payload, signature) = (parts.next()?, parts.next()?);
        if parts.next().is_some() || payload.is_empty() || signature.is_empty() {
            return None;
        }
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.secret).expect("any key length");
        mac.update(payload.as_bytes());
        mac.verify_slice(&URL_SAFE_NO_PAD.decode(signature).ok()?)
            .ok()?;
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()
    }

    // ---- uploads ---------------------------------------------------------------------

    fn create_upload_url(&self, request: &UploadRequest) -> Result<UploadSlot, String> {
        let is_file = match request.kind.as_deref() {
            None | Some("image") => false,
            Some("file") => true,
            Some(other) => {
                return Err(format!(
                    "Expected \"image\" | \"file\" at [\"type\"], got {other:?}"
                ));
            }
        };
        let name = request.name.trim();
        if name.is_empty() || name.chars().count() > 255 {
            return Err("Expected a name of 1 to 255 characters at [\"name\"]".into());
        }
        if is_file {
            if request.mime_type.trim().is_empty() || request.mime_type.chars().count() > 100 {
                return Err("Expected a mimeType of 1 to 100 characters at [\"mimeType\"]".into());
            }
            if !(1..=MAX_FILE_BYTES).contains(&request.size_bytes) {
                return Err(format!(
                    "Expected a value between 1 and {MAX_FILE_BYTES} at [\"sizeBytes\"]"
                ));
            }
        } else {
            if !is_supported_image_mime(&request.mime_type) {
                return Err("Expected \"image/gif\" | \"image/jpeg\" | \"image/png\" | \"image/webp\"\n  at [\"mimeType\"]".into());
            }
            if !(1..=MAX_IMAGE_BYTES).contains(&request.size_bytes) {
                return Err(format!(
                    "Expected a value less than or equal to {MAX_IMAGE_BYTES}\n  at [\"sizeBytes\"]"
                ));
            }
        }
        self.sweep_if_due();
        let attachment_id = pending_id(is_file.then(|| file_extension(name)).as_deref());
        let expires_at = now_ms() + UPLOAD_URL_TTL_MS;
        let token = self.token(&UploadClaims {
            version: 1,
            kind: "attachment-upload".into(),
            attachment_type: if is_file { "file" } else { "image" }.into(),
            attachment_id: attachment_id.clone(),
            name: name.to_owned(),
            mime_type: request.mime_type.clone(),
            size_bytes: request.size_bytes,
            expires_at,
        });
        Ok(UploadSlot {
            attachment_id,
            relative_url: format!("{UPLOAD_ROUTE_PREFIX}/{token}"),
            expires_at,
        })
    }

    fn upload_claims(&self, token: &str) -> Option<UploadClaims> {
        let claims: UploadClaims = self.verified(token)?;
        (claims.kind == "attachment-upload" && claims.expires_at > now_ms()).then_some(claims)
    }

    fn upload_path(&self, claims: &UploadClaims) -> PathBuf {
        let extension = if claims.attachment_type == "file" {
            file_extension(&claims.name)
        } else {
            image_extension(&claims.mime_type, &claims.name)
        };
        self.dir
            .join(format!("{}{extension}", claims.attachment_id))
    }

    /// Removes a pending upload; ids that belong to a thread are left alone.
    pub fn delete_pending(&self, attachment_id: &str) {
        if parse_parts(attachment_id).is_none_or(|p| p.segment != PENDING_SEGMENT) {
            return;
        }
        if let Some(path) = self.path_by_id(attachment_id) {
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(sidecar(&path));
        }
    }

    fn sweep_if_due(&self) {
        static LAST: std::sync::Mutex<Option<u64>> = std::sync::Mutex::new(None);
        let now = now_ms();
        {
            let mut last = LAST.lock().unwrap();
            if last.is_some_and(|at| now.saturating_sub(at) < 15 * 60_000) {
                return;
            }
            *last = Some(now);
        }
        self.sweep_stale(now);
    }

    /// Deletes pending uploads older than a day and partial uploads older than an hour.
    pub fn sweep_stale(&self, now: u64) -> usize {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return 0;
        };
        let mut deleted = 0;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let partial = name.ends_with(".part");
            // A thread's own file can be named like an upload (a thread called `pending-x`): only
            // an id whose thread segment is exactly `pending` is one.
            let is_pending_upload = name
                .rsplit_once('.')
                .and_then(|(stem, _)| parse_parts(stem))
                .is_some_and(|parts| parts.segment == PENDING_SEGMENT);
            let max_age = if partial && name.starts_with("pending-") {
                PARTIAL_MAX_AGE_MS
            } else if !partial && is_pending_upload {
                PENDING_MAX_AGE_MS
            } else {
                continue;
            };
            let age = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| now.saturating_sub(d.as_millis() as u64));
            if age > max_age && std::fs::remove_file(entry.path()).is_ok() {
                deleted += 1;
            }
        }
        deleted
    }

    // ---- reading ---------------------------------------------------------------------

    /// The stored file for an attachment id, if it exists.
    pub fn path_by_id(&self, attachment_id: &str) -> Option<PathBuf> {
        let parts = parse_parts(attachment_id)?;
        if let Some(extension) = parts.extension {
            let path = self.dir.join(format!("{attachment_id}.{extension}"));
            return path.is_file().then_some(path);
        }
        IMAGE_FILE_EXTENSIONS
            .iter()
            .chain([&".bin"])
            .map(|extension| self.dir.join(format!("{attachment_id}{extension}")))
            .find(|path| path.is_file())
    }

    /// Where a message attachment's bytes are (or would be) stored.
    pub fn resolve_path(&self, attachment: &ChatAttachment) -> Option<PathBuf> {
        let id = attachment.id.as_str();
        if id.is_empty() || id.contains(['/', '\\', '.']) {
            return None;
        }
        let extension = match attachment.kind.as_str() {
            "image" => image_extension(&attachment.mime_type, &attachment.name),
            "file" => file_extension(&attachment.name),
            _ => return None,
        };
        Some(self.dir.join(format!("{id}{extension}")))
    }

    // ---- asset URLs ------------------------------------------------------------------

    fn create_asset_url(&self, resource: &Value) -> Result<Value, AssetError> {
        let id = resource["attachmentId"].as_str().unwrap_or_default();
        let path = self.path_by_id(id).ok_or(AssetError::NotFound)?;
        let is_generic_file = parse_parts(id).and_then(|p| p.extension).is_some();
        let inline = resource["disposition"] == "inline";
        // A client-named type is kept only where it cannot make the bytes render as a document.
        let download = is_generic_file && !(inline && inline_preview_mime(&path).is_some());
        let mut claims = json!({
            "version": 1, "kind": "attachment", "attachmentId": id,
            "expiresAt": now_ms() + ASSET_URL_TTL_MS,
        });
        if download {
            claims["download"] = json!(true);
        }
        if let Some(name) = resource["fileName"].as_str() {
            claims["fileName"] = json!(name);
        }
        let file_name = resource["fileName"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| path.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| id.to_owned());
        let mut result = json!({
            "relativeUrl": format!(
                "{ASSET_ROUTE_PREFIX}/{}/{}",
                self.token(&claims),
                urlencode(&file_name)
            ),
            "expiresAt": claims["expiresAt"],
        });
        if !is_generic_file && let Some((width, height)) = image_dimensions(&path) {
            result["imageDimensions"] = json!({"width": width, "height": height});
        }
        Ok(result)
    }

    fn resolve_asset(&self, token: &str, name: &str) -> Option<ResolvedAsset> {
        let claims: Value = self.verified(token)?;
        if claims["expiresAt"].as_u64()? <= now_ms() {
            return None;
        }
        if claims["kind"] == "workspace-file-exact" {
            return crate::workspace_assets::resolve(&claims, name);
        }
        if claims["kind"] == "media-file-exact" {
            return crate::workspace_assets::resolve_media(&claims, name);
        }
        if claims["kind"] != "attachment" {
            return None;
        }
        let path = self.path_by_id(claims["attachmentId"].as_str()?)?;
        Some(ResolvedAsset {
            path,
            download: claims["download"] == true,
            file_name: claims["fileName"].as_str().map(str::to_owned),
            mime_type: claims["mimeType"].as_str().map(str::to_owned),
            content_type: None,
            content_security_policy: None,
        })
    }

    // ---- claiming --------------------------------------------------------------------

    /// Moves pending uploads into `thread_id`: each is copied to a file named for the thread and
    /// the returned attachments carry the new ids. Attachments already in a thread pass through.
    pub fn claim_pending(
        &self,
        thread_id: &str,
        attachments: &[ChatAttachment],
    ) -> Result<Claimed, String> {
        limit_error(attachments).map_or(Ok(()), Err)?;
        let mut seen = std::collections::HashSet::new();
        if !attachments.iter().all(|a| seen.insert(a.id.as_str())) {
            return Err("Duplicate attachment ids are not allowed.".into());
        }
        let mut claimed = Claimed::default();
        for attachment in attachments {
            let pending =
                parse_parts(attachment.id.as_str()).is_some_and(|p| p.segment == PENDING_SEGMENT);
            if !pending {
                claimed.attachments.push(attachment.clone());
                continue;
            }
            match self.claim_one(thread_id, attachment) {
                Ok((attachment, paths)) => {
                    claimed.attachments.push(attachment);
                    claimed.paths.extend(paths);
                }
                Err(error) => {
                    release(&claimed.paths);
                    return Err(error);
                }
            }
        }
        Ok(claimed)
    }

    fn claim_one(
        &self,
        thread_id: &str,
        attachment: &ChatAttachment,
    ) -> Result<(ChatAttachment, Vec<PathBuf>), String> {
        let cannot =
            |reason: &str| format!("Attachment '{}' cannot be sent: {reason}.", attachment.name);
        let segment = thread_segment(thread_id).ok_or_else(|| cannot("invalid thread id"))?;
        let current = self
            .path_by_id(attachment.id.as_str())
            .ok_or_else(|| cannot("attachment not found (removed or expired)"))?;
        let size = std::fs::metadata(&current)
            .map_err(|_| cannot("attachment not found"))?
            .len();
        if size != attachment.size_bytes {
            return Err(cannot("stored size does not match"));
        }
        let extension = parse_parts(attachment.id.as_str()).and_then(|p| p.extension);
        let final_id = format!(
            "{segment}-{}{}",
            uuid::Uuid::new_v4(),
            extension.map(|e| format!("-{e}")).unwrap_or_default()
        );
        let mut normalized = attachment.clone();
        normalized.id = ChatAttachmentId::new(final_id.clone());
        normalized.mime_type = attachment.mime_type.to_ascii_lowercase();
        let expected = self
            .resolve_path(&normalized)
            .ok_or_else(|| cannot("attachment type does not match the upload"))?;
        let final_path = self.dir.join(format!(
            "{final_id}{}",
            current
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy()))
                .unwrap_or_default()
        ));
        if expected != final_path {
            return Err(cannot("attachment type does not match the upload"));
        }
        std::fs::copy(&current, &final_path).map_err(|_| {
            format!(
                "Failed to claim attachment '{}' for this thread.",
                attachment.name
            )
        })?;
        Ok((normalized, vec![final_path]))
    }

    /// Whether every stored (non-pending) attachment of an edit still exists.
    pub fn first_missing(&self, attachments: &[ChatAttachment]) -> Option<String> {
        attachments
            .iter()
            .filter(|a| parse_parts(a.id.as_str()).is_none_or(|p| p.segment != PENDING_SEGMENT))
            .find(|a| self.resolve_path(a).is_some_and(|path| !path.is_file()))
            .map(|a| {
                format!(
                    "Attachment '{}' cannot be sent: attachment not found.",
                    a.name
                )
            })
    }
}

/// Removes files a claim copied (it was not accepted).
pub fn release(paths: &[PathBuf]) {
    for path in paths {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(sidecar(path));
    }
}

fn sidecar(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".txt");
    PathBuf::from(name)
}

/// `getProviderAttachmentLimitError`.
pub fn limit_error(attachments: &[ChatAttachment]) -> Option<String> {
    if attachments.len() > PROVIDER_SEND_TURN_MAX_ATTACHMENTS {
        return Some(format!(
            "You can attach up to {PROVIDER_SEND_TURN_MAX_ATTACHMENTS} files per message or question response."
        ));
    }
    let image_bytes: u64 = attachments
        .iter()
        .filter(|a| a.kind == "image" || is_supported_image_mime(&a.mime_type))
        .map(|a| a.size_bytes)
        .sum();
    (image_bytes > MAX_TOTAL_IMAGE_BYTES).then(|| {
        "Images can total up to 80 MiB per message or question response. Use smaller images or send fewer at once.".into()
    })
}

// ---- ids and extensions ---------------------------------------------------------------

const IMAGE_FILE_EXTENSIONS: [&str; 12] = [
    ".avif", ".bmp", ".gif", ".heic", ".heif", ".ico", ".jpeg", ".jpg", ".png", ".svg", ".tiff",
    ".webp",
];

fn pending_id(extension: Option<&str>) -> String {
    format!(
        "{PENDING_SEGMENT}-{}{}",
        uuid::Uuid::new_v4(),
        id_suffix(extension)
    )
}

fn id_suffix(extension: Option<&str>) -> String {
    match extension {
        None => String::new(),
        Some(extension) => {
            let extension = extension.trim_start_matches('.').to_ascii_lowercase();
            let valid = (1..=10).contains(&extension.len())
                && extension.bytes().all(|b| b.is_ascii_alphanumeric());
            if valid {
                format!("-{extension}")
            } else {
                "-bin".into()
            }
        }
    }
}

/// `attachmentFileExtension`: the lowercase extension, or `.bin`.
fn file_extension(name: &str) -> String {
    let extension = Path::new(name)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
        .unwrap_or_default();
    let valid = (2..=11).contains(&extension.len())
        && extension[1..].bytes().all(|b| b.is_ascii_alphanumeric());
    if extension == ".part" || !valid {
        ".bin".into()
    } else {
        extension
    }
}

/// `inferImageExtension`.
fn image_extension(mime_type: &str, file_name: &str) -> String {
    let from_mime = match mime_type.to_ascii_lowercase().as_str() {
        "image/avif" => Some(".avif"),
        "image/bmp" => Some(".bmp"),
        "image/gif" => Some(".gif"),
        "image/heic" => Some(".heic"),
        "image/heif" => Some(".heif"),
        "image/jpeg" | "image/jpg" => Some(".jpg"),
        "image/png" => Some(".png"),
        "image/svg+xml" => Some(".svg"),
        "image/tiff" => Some(".tiff"),
        "image/webp" => Some(".webp"),
        _ => None,
    };
    if let Some(extension) = from_mime {
        return extension.into();
    }
    let from_name = file_name
        .trim()
        .rsplit_once('.')
        .map(|(_, e)| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default();
    if IMAGE_FILE_EXTENSIONS.contains(&from_name.as_str()) {
        from_name
    } else {
        ".bin".into()
    }
}

fn mime_for_extension(extension: &str) -> Option<&'static str> {
    Some(
        match extension
            .trim_start_matches('.')
            .to_ascii_lowercase()
            .as_str()
        {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            "bmp" => "image/bmp",
            "avif" => "image/avif",
            "heic" => "image/heic",
            "heif" => "image/heif",
            "tiff" => "image/tiff",
            "ico" => "image/x-icon",
            _ => return None,
        },
    )
}

fn inline_preview_mime(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_string_lossy().into_owned();
    match extension.to_ascii_lowercase().as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" => mime_for_extension(&extension),
        "pdf" => Some("application/pdf"),
        // A page `html_render` published; served sandboxed (`HTML_CONTENT_SECURITY_POLICY`).
        "html" | "htm" => Some("text/html"),
        _ => None,
    }
}

struct IdParts<'a> {
    segment: &'a str,
    extension: Option<&'a str>,
}

/// Splits `<thread segment>-<uuid>[-<ext>]`.
fn parse_parts(id: &str) -> Option<IdParts<'_>> {
    if id.is_empty() || id.contains(['/', '\\', '.', '\0']) {
        return None;
    }
    let shape = [8usize, 4, 4, 4, 12];
    let parts: Vec<&str> = id.split('-').collect();
    // The last window that holds a uuid, as the greedy segment of T3's pattern would pick.
    for start in (1..parts.len().saturating_sub(4)).rev() {
        let window = &parts[start..start + 5];
        let is_uuid = window
            .iter()
            .zip(shape)
            .all(|(p, n)| p.len() == n && p.bytes().all(|b| b.is_ascii_hexdigit()));
        let tail = &parts[start + 5..];
        let extension_ok = match tail {
            [] => true,
            [e] => (1..=10).contains(&e.len()) && e.bytes().all(|b| b.is_ascii_alphanumeric()),
            _ => false,
        };
        let segment_ok = parts[..start]
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
        if is_uuid && extension_ok && segment_ok {
            let segment_len = parts[..start].iter().map(|p| p.len()).sum::<usize>() + start - 1;
            return Some(IdParts {
                segment: &id[..segment_len],
                extension: tail.first().copied(),
            });
        }
    }
    None
}

/// `toSafeThreadAttachmentSegment`.
fn thread_segment(thread_id: &str) -> Option<String> {
    let mut segment = String::new();
    for c in thread_id.trim().to_ascii_lowercase().chars() {
        let c = if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            c
        } else {
            '-'
        };
        if c == '-' && segment.ends_with('-') {
            continue;
        }
        segment.push(c);
    }
    let segment = segment.trim_matches(['-', '_']);
    let mut segment: String = segment.chars().take(80).collect();
    while segment.ends_with(['-', '_']) {
        segment.pop();
    }
    if segment.is_empty() {
        None
    } else if segment == PENDING_SEGMENT {
        Some("_pending".into())
    } else {
        Some(segment)
    }
}

pub(crate) fn urlencode(name: &str) -> String {
    let mut out = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Width and height from an image's header (PNG, GIF, JPEG, WebP).
pub(crate) fn image_dimensions(path: &Path) -> Option<(u32, u32)> {
    use std::io::Read;
    let mut head = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(256 * 1024)
        .read_to_end(&mut head)
        .ok()?;
    image_size(&head)
}

pub fn image_size(b: &[u8]) -> Option<(u32, u32)> {
    let be32 = |i: usize| {
        b.get(i..i + 4)
            .map(|s| u32::from_be_bytes(s.try_into().unwrap()))
    };
    let le16 = |i: usize| {
        b.get(i..i + 2)
            .map(|s| u16::from_le_bytes(s.try_into().unwrap()) as u32)
    };
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((be32(16)?, be32(20)?));
    }
    if b.starts_with(b"GIF8") {
        return Some((le16(6)?, le16(8)?));
    }
    if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP") {
        return match b.get(12..16)? {
            b"VP8X" => {
                let w = 1 + u32::from_le_bytes([*b.get(24)?, *b.get(25)?, *b.get(26)?, 0]);
                let h = 1 + u32::from_le_bytes([*b.get(27)?, *b.get(28)?, *b.get(29)?, 0]);
                Some((w, h))
            }
            b"VP8 " => Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
            b"VP8L" => {
                let bits = u32::from_le_bytes(b.get(21..25)?.try_into().ok()?);
                Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
            }
            _ => None,
        };
    }
    if b.starts_with(&[0xff, 0xd8]) {
        let mut i = 2;
        while i + 9 < b.len() {
            if b[i] != 0xff {
                i += 1;
                continue;
            }
            let marker = b[i + 1];
            if marker == 0xff {
                i += 1;
                continue;
            }
            let length = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
            if (0xc0..=0xcf).contains(&marker) && ![0xc4, 0xc8, 0xcc].contains(&marker) {
                let h = u16::from_be_bytes([b[i + 5], b[i + 6]]) as u32;
                let w = u16::from_be_bytes([b[i + 7], b[i + 8]]) as u32;
                return Some((w, h));
            }
            i += 2 + length;
        }
    }
    None
}

// ---- RPC and HTTP ---------------------------------------------------------------------

enum AssetError {
    NotFound,
}

pub(crate) fn register(
    registry: &mut Registry,
    store: &AttachmentStore,
    orchestrator: &crate::orchestrator::Orchestrator,
) {
    let s = store.clone();
    registry.register_unary(
        "attachments.createUploadUrl",
        AuthScope::OrchestrationOperate,
        move |_, request: UploadRequest| {
            let s = s.clone();
            async move {
                let slot = s.create_upload_url(&request).map_err(RpcError::defect)?;
                Ok(json!({
                    "attachmentId": slot.attachment_id,
                    "relativeUrl": slot.relative_url,
                    "expiresAt": slot.expires_at,
                }))
            }
        },
    );
    let s = store.clone();
    registry.register_unary(
        "attachments.delete",
        AuthScope::OrchestrationOperate,
        move |_, input: DeleteInput| {
            let s = s.clone();
            async move {
                s.delete_pending(&input.attachment_id);
                Ok(Value::Null)
            }
        },
    );
    let s = store.clone();
    let o = orchestrator.clone();
    registry.register_unary(
        "assets.createUrl",
        AuthScope::OrchestrationRead,
        move |_, input: AssetInput| {
            let (s, o) = (s.clone(), o.clone());
            async move {
                if input.resource["_tag"] == "workspace-file" {
                    return crate::workspace_assets::create_url(&o, &s, &input.resource).await;
                }
                if input.resource["_tag"] == "media-file" {
                    return crate::workspace_assets::create_media_url(&o, &s, &input.resource)
                        .await;
                }
                if input.resource["_tag"] != "attachment" {
                    return Err(RpcError::defect(
                        "This server serves only attachment, workspace-file and media-file assets.",
                    ));
                }
                s.create_asset_url(&input.resource)
                    .map_err(|AssetError::NotFound| {
                        RpcError::Fail(json!({
                            "_tag": "AssetAttachmentNotFoundError",
                            "resource": input.resource,
                        }))
                    })
            }
        },
    );
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteInput {
    attachment_id: String,
}

#[derive(Deserialize)]
struct AssetInput {
    resource: Value,
}

/// `POST /api/attachments/upload/{token}` and `GET /api/assets/{token}/{name}`. The signed token
/// is the credential, as in T3.
pub(crate) fn routes(store: AttachmentStore) -> Router {
    Router::new()
        .route("/api/attachments/upload/{token}", post(upload))
        .route("/api/assets/{token}/{name}", get(asset))
        .layer(crate::http::cors())
        .with_state(store)
}

fn text(status: StatusCode, message: &str) -> Response {
    (status, message.to_owned()).into_response()
}

async fn upload(
    State(store): State<AttachmentStore>,
    UrlPath(token): UrlPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(claims) = store.upload_claims(&token) else {
        return text(StatusCode::NOT_FOUND, "Not Found");
    };
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .map(str::parse::<u64>);
    if let Some(declared) = declared
        && declared.ok() != Some(claims.size_bytes)
    {
        return text(
            StatusCode::BAD_REQUEST,
            "Content-Length must match the upload size.",
        );
    }
    let final_path = store.upload_path(&claims);
    let part_path = PathBuf::from(format!(
        "{}.{}.part",
        final_path.display(),
        uuid::Uuid::new_v4()
    ));
    let outcome = write_upload(&store.dir, &part_path, &final_path, &claims, body).await;
    let _ = tokio::fs::remove_file(&part_path).await;
    match outcome {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err((status, detail)) => text(status, &detail),
    }
}

async fn write_upload(
    dir: &Path,
    part: &Path,
    target: &Path,
    claims: &UploadClaims,
    body: Body,
) -> Result<(), (StatusCode, String)> {
    let failed = |_: std::io::Error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to persist upload.".to_owned(),
        )
    };
    tokio::fs::create_dir_all(dir).await.map_err(failed)?;
    let mut file = tokio::fs::File::create(part).await.map_err(failed)?;
    let mut received = 0u64;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|_| (StatusCode::BAD_REQUEST, "Upload was interrupted.".into()))?;
        received += chunk.len() as u64;
        if received > claims.size_bytes {
            break;
        }
        file.write_all(&chunk).await.map_err(failed)?;
    }
    file.flush().await.map_err(failed)?;
    drop(file);
    if received != claims.size_bytes {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("Body was {received} bytes, expected {}.", claims.size_bytes),
        ));
    }
    // Publishing without replacement keeps an upload immutable.
    match tokio::fs::hard_link(part, target).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let (a, b) = (
                tokio::fs::read(part).await.map_err(failed)?,
                tokio::fs::read(target).await.map_err(failed)?,
            );
            if a == b {
                Ok(())
            } else {
                Err((StatusCode::CONFLICT, "Attachment already uploaded.".into()))
            }
        }
        Err(_) => tokio::fs::copy(part, target)
            .await
            .map(|_| ())
            .map_err(failed),
    }
}

async fn asset(
    State(store): State<AttachmentStore>,
    UrlPath((token, name)): UrlPath<(String, String)>,
) -> Response {
    let resolving = store.clone();
    let Some(asset) = tokio::task::spawn_blocking(move || resolving.resolve_asset(&token, &name))
        .await
        .ok()
        .flatten()
    else {
        return text(StatusCode::NOT_FOUND, "Not Found");
    };
    let Ok(bytes) = tokio::fs::read(&asset.path).await else {
        return text(StatusCode::NOT_FOUND, "Not Found");
    };
    let extension = asset
        .path
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    let content_type = if let Some(fixed) = asset.content_type {
        fixed.to_owned()
    } else if asset.download {
        asset
            .mime_type
            .clone()
            .unwrap_or_else(|| "application/octet-stream".into())
    } else {
        inline_preview_mime(&asset.path)
            .or_else(|| mime_for_extension(&extension))
            .unwrap_or("application/octet-stream")
            .to_owned()
    };
    let mut response = Response::new(Body::from(bytes));
    let headers = response.headers_mut();
    let served_type = if content_type == "text/html" {
        "text/html; charset=utf-8".to_owned()
    } else {
        content_type.clone()
    };
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&served_type)
            .unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    let policy = asset
        .content_security_policy
        .or((content_type == "text/html").then_some(HTML_CONTENT_SECURITY_POLICY));
    if let Some(policy) = policy {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(policy),
        );
    }
    if asset.download {
        let name = asset
            .file_name
            .or_else(|| {
                asset
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "attachment".into());
        let disposition = format!("attachment; filename*=UTF-8''{}", urlencode(&name));
        if let Ok(value) = HeaderValue::from_str(&disposition) {
            headers.insert(header::CONTENT_DISPOSITION, value);
        }
    }
    response
}

impl kiln_html::PageStore for AttachmentStore {
    fn save(&self, thread_id: &str, html: &str) -> Option<String> {
        self.save_thread_file(thread_id, "html", html.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, AttachmentStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = AttachmentStore::new(dir.path().join("attachments"), vec![7; 32]);
        std::fs::create_dir_all(store.dir()).unwrap();
        (dir, store)
    }

    fn attachment(kind: &str, id: &str, name: &str, mime: &str, size: u64) -> ChatAttachment {
        ChatAttachment {
            kind: kind.into(),
            id: ChatAttachmentId::new(id),
            name: name.into(),
            mime_type: mime.into(),
            size_bytes: size,
            source: None,
        }
    }

    #[test]
    fn ids_split_into_thread_segment_uuid_and_extension() {
        let uuid = "0457b914-3208-48de-86a6-71531af65cd9";
        let id = format!("pending-{uuid}");
        let parts = parse_parts(&id).unwrap();
        assert_eq!((parts.segment, parts.extension), ("pending", None));
        let id = format!("my-thread_1-{uuid}-txt");
        let parts = parse_parts(&id).unwrap();
        assert_eq!(
            (parts.segment, parts.extension),
            ("my-thread_1", Some("txt"))
        );
        assert!(parse_parts(uuid).is_none(), "a segment is required");
        assert!(parse_parts(&format!("pending-{uuid}.png")).is_none());
        assert!(parse_parts("../etc/passwd").is_none());
    }

    #[test]
    fn thread_segments_are_safe_and_never_pending() {
        assert_eq!(
            thread_segment("Thread ABC/1").as_deref(),
            Some("thread-abc-1")
        );
        assert_eq!(thread_segment("pending").as_deref(), Some("_pending"));
        assert_eq!(thread_segment("---"), None);
    }

    #[test]
    fn extensions_follow_the_type_not_the_client() {
        assert_eq!(file_extension("Notes.TXT"), ".txt");
        assert_eq!(file_extension("noext"), ".bin");
        assert_eq!(file_extension("evil.part"), ".bin");
        assert_eq!(image_extension("image/jpeg", "x.png"), ".jpg");
        assert_eq!(image_extension("application/x", "a.PNG"), ".png");
        assert_eq!(image_extension("application/x", "a.exe"), ".bin");
    }

    #[test]
    fn a_pending_upload_is_claimed_into_a_thread_and_the_pending_copy_stays() {
        let (_dir, store) = store();
        let id = pending_id(None);
        std::fs::write(store.dir().join(format!("{id}.png")), b"12345").unwrap();
        let wire = attachment("image", &id, "a.png", "IMAGE/PNG", 5);
        let claimed = store.claim_pending("thread-1", &[wire]).unwrap();
        let [done] = claimed.attachments.as_slice() else {
            panic!()
        };
        assert!(done.id.as_str().starts_with("thread-1-"), "{}", done.id);
        assert_eq!(done.mime_type, "image/png");
        assert_eq!(
            std::fs::read(store.resolve_path(done).unwrap()).unwrap(),
            b"12345"
        );
        assert!(
            store.path_by_id(&id).is_some(),
            "the pending copy is a retry source"
        );
    }

    #[test]
    fn a_claim_refuses_a_size_mismatch_a_type_mismatch_and_duplicates() {
        let (_dir, store) = store();
        let id = pending_id(None);
        std::fs::write(store.dir().join(format!("{id}.png")), b"12345").unwrap();
        let wrong_size = attachment("image", &id, "a.png", "image/png", 9);
        assert!(
            store
                .claim_pending("t", &[wrong_size])
                .unwrap_err()
                .contains("stored size")
        );
        let wrong_type = attachment("image", &id, "a.gif", "image/gif", 5);
        assert!(
            store
                .claim_pending("t", &[wrong_type])
                .unwrap_err()
                .contains("type does not match")
        );
        let good = attachment("image", &id, "a.png", "image/png", 5);
        assert!(
            store
                .claim_pending("t", &[good.clone(), good])
                .unwrap_err()
                .contains("Duplicate")
        );
        let missing = attachment("image", &pending_id(None), "a.png", "image/png", 5);
        assert!(
            store
                .claim_pending("t", &[missing])
                .unwrap_err()
                .contains("not found")
        );
    }

    #[test]
    fn limits_count_attachments_and_total_image_bytes() {
        let many: Vec<_> = (0..101)
            .map(|i| attachment("file", &format!("a{i}"), "a", "text/plain", 1))
            .collect();
        assert!(limit_error(&many).unwrap().contains("up to 100"));
        let huge: Vec<_> = (0..9)
            .map(|i| attachment("image", &format!("a{i}"), "a", "image/png", MAX_IMAGE_BYTES))
            .collect();
        assert!(limit_error(&huge).unwrap().contains("80 MiB"));
        assert_eq!(limit_error(&huge[..8]), None);
    }

    #[test]
    fn headers_of_each_image_format_give_their_size() {
        let png = [
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R',
            0, 0, 1, 0, 0, 0, 0, 0x80,
        ];
        assert_eq!(image_size(&png), Some((256, 128)));
        let gif = *b"GIF89a\x10\x00\x20\x00";
        assert_eq!(image_size(&gif), Some((16, 32)));
        let jpeg = [0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0, 0x20, 0, 0x30, 3, 0, 0];
        assert_eq!(image_size(&jpeg), Some((48, 32)));
    }

    #[test]
    fn the_sweep_removes_only_stale_pending_uploads_never_a_threads_files() {
        let (_dir, store) = store();
        let uuid = "0457b914-3208-48de-86a6-71531af65cd9";
        // A thread whose own id starts with "pending-" owns files named like pending uploads.
        let thread_file = store.dir().join(format!("pending-x-{uuid}.png"));
        let stale_upload = store.dir().join(format!("pending-{uuid}.png"));
        let stale_part = store.dir().join(format!("pending-{uuid}.png.abc.part"));
        for path in [&thread_file, &stale_upload, &stale_part] {
            std::fs::write(path, b"x").unwrap();
        }
        let far_future = now_ms() + 3 * 24 * 60 * 60_000;
        assert_eq!(store.sweep_stale(far_future), 2);
        assert!(thread_file.exists());
        assert!(!stale_upload.exists() && !stale_part.exists());
    }

    #[test]
    fn tokens_verify_only_with_the_key_that_signed_them() {
        let (_dir, store) = store();
        let token = store.token(&json!({"a": 1}));
        assert_eq!(store.verified::<Value>(&token), Some(json!({"a": 1})));
        let other = AttachmentStore::new(PathBuf::new(), vec![9; 32]);
        assert_eq!(other.verified::<Value>(&token), None);
        assert_eq!(store.verified::<Value>("x.y.z"), None);
    }
}
