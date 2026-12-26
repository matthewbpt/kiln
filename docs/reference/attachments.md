# Message attachments

How T3 sends images and files with a message, what the wire carries, and what Kiln does about
it (ticket F1). Sources: `apps/server/src/{attachmentStore,attachmentPaths,assets/AttachmentUpload,
assets/AssetAccess,http,ws}.ts`, `orchestration-v2/{AttachmentClaims,ThreadMessageIntake}.ts`,
`packages/contracts/src/{chatAttachment,assets}.ts`, `packages/provider-core/src/server/
attachmentPrompt.ts`, the adapters, and `packages/client-runtime/src/state/attachment*.ts`.
Frames below were captured from a real T3 0.1.13 server (`crates/kiln-server/tests/attachments_oracle.rs`;
the exits are kept in `fixtures/ws/oracle/attachments.json` and checked by `tests/attachments.rs`).

## 1. The wire

A message names its attachments as `ChatAttachment[]` in `message.dispatch.attachments`,
`thread.create`/`orchestration.launchThread` `initialMessage.attachments`, `queued-run.edit.attachments`
and `runtime-request.respond.attachmentsByQuestionId`. They come back in the thread projection's
`messages[].attachments` and `user_message` turn items.

```
{type:"image", id, name, mimeType: "image/*", sizeBytes ≤ 10 MiB, source?: SnapShotSource}
{type:"file",  id, name, mimeType, sizeBytes 1…50 MiB, source?: {_tag:"pasted-text"}}
{type: <anything else>, id, name, mimeType, sizeBytes}        // unknown types pass through
```

Limits (`chatAttachment.ts`): at most **100** attachments per message; images total ≤ **80 MiB**;
provider-native image types are `image/gif|jpeg|png|webp`. The server advertises
`capabilities.attachmentUploads: true` and `capabilities.fileAttachments.maxUploadBytes` (52428800)
in the environment descriptor; clients clamp their own limit to the contract's.

### Upload (two steps, HTTP carries the bytes)

1. RPC `attachments.createUploadUrl` (`orchestration:operate`), input
   `{type?: "image"|"file", name, mimeType, sizeBytes}` (an image's `mimeType` must be one of the four
   native types and `sizeBytes` 1…10 MiB; a file's 1…50 MiB). Result:
   `{attachmentId, relativeUrl: "/api/attachments/upload/<payload>.<sig>", expiresAt}` (valid 10 min).
   Invalid inputs fail as a **defect** (`{"_tag":"Failure","cause":[{"_tag":"Die","defect":"Expected … at [\"mimeType\"]"}]}`).
2. `POST <relativeUrl>` with the raw bytes. No bearer: the signed token is the credential. `204` on
   success; `400 "Content-Length must match the upload size."` when the header disagrees; `404` for a
   bad or expired token; `409` if the id was uploaded with different bytes.

The slot id is `pending-<uuid>`; a **file** id carries its extension, `pending-<uuid>-txt`
(`bin` when the name has none). The stored file is `<id><ext>`: for images the extension comes from
the MIME type (`.png`, `.jpg`, …), for files from the name (lowercased, `.bin` if odd, never `.part`).
`attachments.delete {attachmentId}` removes a pending upload (result `null`); pending uploads older
than 24 h (and `.part` files older than 1 h) are swept.

### Sending: claiming

`message.dispatch` names the `pending-…` ids. The server *claims* them (`AttachmentClaims.ts`):
limits are checked, duplicate ids refused, then each pending upload is **copied** to a thread-scoped
id `<thread segment>-<uuid>[-ext]` (segment: the thread id lowercased, non `[a-z0-9_-]` → `-`,
≤ 80 chars; a thread called `pending` becomes `_pending`), checking that the stored size equals
`sizeBytes` and that the type matches the upload. The message keeps the new ids. The pending copy stays
(a retry source) until swept. A failed claim rejects the command (`Attachment 'x' cannot be sent: …`).
Claiming is skipped for a replayed command (its receipt answers). Captured against the real server:
`pending-…` → `attachments-compat-thread-7acbd474-a09a-4f26-a27f-91bd34befb4e`.

### Showing: asset URLs

RPC `assets.createUrl {resource:{_tag:"attachment", attachmentId, fileName?, mimeType?, disposition?:"inline"|"attachment"}}`
→ `{relativeUrl:"/api/assets/<payload>.<sig>/<file name>", expiresAt (~50 min), imageDimensions?:{width,height}}`.
A missing id fails with the typed error `AssetAttachmentNotFoundError {resource}`. `GET` the URL (no
bearer) → the bytes, `content-type` from the stored extension, `cache-control: private, max-age=3600`,
`x-content-type-options: nosniff`; files without an inline-safe type are served as downloads.

### Showing: workspace images (the file viewer, F11)

`assets.createUrl {resource:{_tag:"workspace-file", threadId, path}}` signs a URL for an image in
the thread's workspace (its worktree, else its project folder), as T3's file viewer asks for them
(frames in `fixtures/ws/oracle/workspace-assets.json`, captured from a real server by
`kiln-server/tests/workspace_assets_oracle.rs`). Result as above (`relativeUrl`, `expiresAt` ~60 min,
`imageDimensions` for PNG/JPEG/GIF/WebP, never for SVG; `fileRevision` only for HTML, which we do not
serve). The token's claims are `{version:1, kind:"workspace-file-exact", workspaceRoot, relativePath,
expiresAt}`; the URL's last segment must be the file's name and the file is resolved again on every
GET (a file turned into a link out of the workspace answers 404). The type comes from the
extension (any case): `.png .jpg .jpeg .gif .webp .svg .bmp .avif .heic .heif .tif .tiff .ico`; SVG is
sent with `content-security-policy: default-src 'none'; style-src 'unsafe-inline'; sandbox`. Refusals are
typed errors carrying `resource`: `AssetWorkspaceContextResolutionError` (unknown thread, with a
`cause {name, message, cause}`), `AssetWorkspacePathValidationError` (`../x`, or an absolute path
outside the root; cause `WorkspacePathOutsideRootError`; an absolute path inside the root is accepted),
`AssetPreviewTypeValidationError` (not an image, a folder), `AssetWorkspaceAssetNotFoundError`
(missing, or a link out of the root). T3 has no size limit on the asset; the app's own is 64 MiB
(`Content-Length` is checked before reading) and shows *This file is too large to preview*.

`assets.persistChatAttachments` is the older path (base64 data URLs, images only); T3's clients use
the upload flow above.

## 2. What the provider gets

Every attachment, image or not, adds a line to the prompt text (`providerMessageTextWithAttachmentPaths`):

    <text>\n\n[Attached image "shot.png" is saved at: /abs/path/attachments/<id>.png]

so an agent that cannot take images can still open the file (the agent is given the attachments
directory as an extra root). On top of that:

| provider | native images |
|---|---|
| Claude (stream-json) | the user message `content` becomes an array: a `{type:"image",source:{type:"base64",media_type,data}}` block per native image (type sniffed from the bytes, falling back to the declared one), then one `text` block. PDFs also go as `document` blocks within a page/byte budget (not done here). Unsupported image types fail the turn. |
| Codex (app-server) | `turn/start.input` and `turn/steer.input` = `[{type:"text",text}, {type:"image",url:"data:<mime>;base64,…"}…]`; Kiln sends paths instead (§3) |
| ACP (Antigravity, …) | `session/prompt.prompt` = text block, then `{type:"image",data,mimeType}` blocks — only when the agent's `promptCapabilities.image` is true (a flavor may force it) |

## 3. Kiln

| piece | where |
|---|---|
| store, ids, claims, signing, upload and asset routes, RPCs | `kiln-server/src/attachments.rs` (key: `asset-access-signing-key` in the auth DB) |
| claim on `message.dispatch` / `queued-run.edit` (and so `launchThread`'s first message) | `Orchestrator::dispatch` |
| turn input | `kiln-providers` `TurnMessage.attachments: Vec<TurnAttachment>`, built in `effects.rs`; Claude `claude/session.rs`, Codex `codex/session.rs`, ACP `acp/session.rs` |
| rules (classify, limits) and `EnvironmentClient::{upload,discard,fetch}_attachment` | `kiln-client/src/attachments.rs` |
| composer list, previews, `Command::{SendMessage,LaunchThread}.attachments`, `LoadAttachment` | `kiln-app/src/model/attachments.rs`, `client/mod.rs` |
| view: paste (`Textarea::on_paste`), drop (`ExternalPaths`), paperclip, strip, transcript | `kiln-app/src/ui/attachments.rs` |

Behaviour notes:

- **Codex gets image paths**, `{type:"localImage",path:"/abs/path"}`, where T3 sends data URLs: over
  Codex's socket a message holds 64 MB, about 48 MB of images as base64, and the composer allows 80.
  Checked with codex-cli 0.177.4: Codex reads the file as it takes the turn or steer (deleting it
  afterwards is harmless) and goes by its contents, not its extension; 80 MB of images reached the
  model. A file it can't read doesn't fail the turn, only the model is told, so Kiln tries each file
  first and fails the turn itself.
- **Classification** (`classifyComposerAttachmentFile`): a supported image type, or an untyped /
  `application/octet-stream` file with an image extension, is an image; SVG is a file; any other
  `image/*` is refused ("cannot be sent"); everything else is a file. Empty files are refused.
- The same bytes under the same name pasted twice are one attachment.
- An image-only message (no text) can be sent.
- Uploads happen when the message is sent, one after another; if one fails the message is not sent
  and the ones already up are deleted. A new-thread draft keeps its attachments until the server has
  the thread, so a refused launch can be resent.
- Clicking a sent image's thumbnail (or Enter/Space on it) opens it in a full-window viewer (IMG1, `model/image_viewer.rs`, `ui/image_viewer.rs`): the bytes the thumbnail already has, contained and never scaled up, with its name and `(n/m)`; arrows and Left/Right step through that message's images, Escape, the close button or the backdrop close it. A loading or failed image shows a card (Retry asks for a new asset URL), undecodable bytes say so. Only user-message images open. Screenshot: `img/image-viewer.png`.
- The transcript shows images as 128 px thumbnails (a fixed size, so a row's height does not change
  when the bytes arrive) and files as chips with name and size. A message sent from this computer
  keeps the bytes it already has (matched to the server's copy by position, then name and size); others fetch them through `assets.createUrl`.
- Verified against a real T3 server (`kiln-client/tests/real_t3.rs`, `--ignored`): our client uploads
  an image and a file, the real server claims them into the thread, and serves the image back.

Screenshots: `img/attachments-composer.png`, `img/attachments-sent.png`
(`cargo run -p kiln-app --example screenshot -- out.png --demo --attach [--send-attached]`).

## 4. Not done

- `assets.persistChatAttachments` (base64) and other `assets.createUrl` resources (only `attachment` and `workspace-file`; `media-file`, `draft-workspace-file`, HTML/PDF/font/office previews, `fileRevision`, project favicons are not served).
- Range requests and conditional GETs on asset URLs.
- PDF `document` blocks for Claude; `.txt` text-extraction sidecars; stale-upload cleanup runs only
  when an upload URL is minted (as T3 does) and not at startup.
- `attachment.cleanup` on thread delete (the effect type is reserved in the outbox; files stay).
- Question-answer attachments (`attachmentsByQuestionId`) and `t3_attachment_*` MCP tools.
- Pasted-text attachments (`source: pasted-text`), snap-shot sources, video previews, image zoom and pan in the viewer, opening composer or agent-reply images,
  HEIC conversion, restoring drafts' attachments across restarts.
- Drag and drop targets only the composer card (T3 also accepts drops over the thread).
- A message whose upload fails is not sent, and its composer has already been emptied: the files are
  lost (the transcript shows the error). The decoded-image cache of the view is never evicted.
- Linked-environment launches refuse attachments (as in `kiln-mcp/forward.rs`).
