//! Attachments in the UI: adding files to the composer (paste, drop, the paperclip), the strip of
//! thumbnails and chips above the text, and the same for a sent message in the transcript.
//! The list itself is `model::attachments`; this is its view and its inputs.

use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::assets::IconName as FileIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::*;

use super::Workspace;
use crate::model::files::format_bytes;
use crate::model::{AttachmentKind, ComposerAttachment, ComposerTarget, ItemId, MessageAttachment};
use crate::theme::{ActiveTokens as _, Tokens};

/// Side of a thumbnail, in the composer and in the transcript (fixed, so a message's height is
/// known before its image has loaded).
const THUMBNAIL: f32 = 72.;
const TRANSCRIPT_THUMBNAIL: f32 = 128.;

impl Workspace {
    /// Adds a file to the open composer. A file that cannot be sent is reported as a notice.
    pub fn attach_bytes(
        &mut self,
        name: &str,
        mime_type: &str,
        bytes: Arc<[u8]>,
        cx: &mut Context<Self>,
    ) {
        let target = self.state.composer_target();
        self.attach_bytes_to(&target, name, mime_type, bytes, cx);
    }

    fn attach_bytes_to(
        &mut self,
        target: &ComposerTarget,
        name: &str,
        mime_type: &str,
        bytes: Arc<[u8]>,
        cx: &mut Context<Self>,
    ) {
        if let Err(message) = self
            .state
            .add_composer_attachment_to(target, name, mime_type, bytes)
        {
            self.notice = Some(message);
        }
        cx.notify();
    }

    /// Sends the open composer as it is (the screenshot example).
    pub fn send_for_screenshot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_composer(window, cx);
    }

    /// Reads files from disk (a drop, the picker, files copied in Finder) and adds them.
    pub fn attach_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        // Reading takes a moment: the files belong to the composer that is open now.
        let target = self.state.composer_target();
        for path in paths {
            let name = path
                .file_name()
                .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned());
            let mime = kiln_client::attachments::guess_mime(&name);
            // Refuse a file too large before reading it.
            let size = std::fs::metadata(&path).map_or(0, |m| m.len());
            if path.is_dir() {
                self.notice = Some(format!("'{name}' is a folder."));
                continue;
            }
            if size > 0
                && let Err(message) = kiln_client::attachments::check(&name, mime, size)
            {
                self.notice = Some(message);
                continue;
            }
            let read = cx.background_spawn(async move { std::fs::read(&path) });
            let target = target.clone();
            cx.spawn(async move |this, cx| {
                let outcome = read.await;
                this.update(cx, |this, cx| match outcome {
                    Ok(bytes) => this.attach_bytes_to(&target, &name, mime, Arc::from(bytes), cx),
                    Err(error) => {
                        this.notice = Some(format!("Could not read '{name}': {error}"));
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
        }
        cx.notify();
    }

    /// Opens the system file picker and attaches what is chosen.
    pub(super) fn pick_attachments(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await {
                this.update(cx, |this, cx| this.attach_paths(paths, cx))
                    .ok();
            }
        })
        .detach();
    }

    /// A paste: images and copied files become attachments. `true` when it was one (the text
    /// field then inserts nothing); otherwise the text field pastes the text itself.
    pub(super) fn paste_attachments(
        &mut self,
        clipboard: &ClipboardItem,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut took = false;
        for entry in clipboard.entries() {
            match entry {
                ClipboardEntry::Image(image) => {
                    self.pasted_images += 1;
                    let extension = match image.format {
                        ImageFormat::Jpeg => "jpg",
                        ImageFormat::Webp => "webp",
                        ImageFormat::Gif => "gif",
                        _ => "png",
                    };
                    let name = format!("pasted-image-{}.{extension}", self.pasted_images);
                    self.attach_bytes(
                        &name,
                        image.format.mime_type(),
                        Arc::from(image.bytes.as_slice()),
                        cx,
                    );
                    took = true;
                }
                ClipboardEntry::ExternalPaths(paths) => {
                    self.attach_paths(paths.paths().to_vec(), cx);
                    took = true;
                }
                ClipboardEntry::String(_) => {}
            }
        }
        // Text that comes with a copied file (its name) is not what was meant.
        took
    }

    /// The decoded image for some bytes, kept so each frame does not hash and decode again.
    pub(super) fn image_for(
        &mut self,
        key: &str,
        mime_type: &str,
        bytes: &Arc<[u8]>,
    ) -> Arc<Image> {
        self.images
            .entry(key.to_owned())
            .or_insert_with(|| {
                let format = match mime_type {
                    "image/jpeg" => ImageFormat::Jpeg,
                    "image/gif" => ImageFormat::Gif,
                    "image/webp" => ImageFormat::Webp,
                    "image/svg+xml" => ImageFormat::Svg,
                    "image/bmp" => ImageFormat::Bmp,
                    "image/x-icon" => ImageFormat::Ico,
                    _ => ImageFormat::Png,
                };
                Arc::new(Image::from_bytes(format, bytes.to_vec()))
            })
            .clone()
    }

    /// The thumbnails and chips above the composer's text, or nothing when it has no files.
    pub(super) fn render_composer_attachments(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let items: Vec<ComposerAttachment> = self.state.composer_attachments().to_vec();
        if items.is_empty() {
            return None;
        }
        let tokens = *cx.tokens();
        let tiles: Vec<AnyElement> = items
            .iter()
            .map(|item| {
                let id = item.id;
                let remove = div()
                    .id(SharedString::from(format!("attachment-remove-{id}")))
                    .test_support()
                    .absolute()
                    .top_0p5()
                    .right_0p5()
                    .size_4()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(tokens.background.opacity(0.85))
                    .text_color(tokens.foreground)
                    .cursor_pointer()
                    .hover(|s| s.bg(tokens.accent))
                    .child(Icon::new(IconName::Close).size(px(10.)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.remove_composer_attachment(id);
                        cx.notify();
                    }));
                let body = match item.kind {
                    AttachmentKind::Image => {
                        let image =
                            self.image_for(&format!("composer-{id}"), &item.mime_type, &item.bytes);
                        thumbnail(image, THUMBNAIL, &tokens).into_any_element()
                    }
                    AttachmentKind::File => {
                        file_chip(&item.name, item.size(), &tokens).into_any_element()
                    }
                };
                div()
                    .id(SharedString::from(format!("attachment-{id}")))
                    .test_support()
                    .relative()
                    .child(body)
                    .child(remove)
                    .into_any_element()
            })
            .collect();
        Some(
            div()
                .id("composer-attachments")
                .test_support()
                .flex()
                .flex_wrap()
                .gap_2()
                .px_3()
                .pt_3()
                .children(tiles)
                .into_any_element(),
        )
    }

    /// What a sent message carries: thumbnails for images, chips for the rest.
    pub(super) fn render_message_attachments(
        &mut self,
        message: &ItemId,
        attachments: &[MessageAttachment],
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if attachments.is_empty() {
            return None;
        }
        let mut position = 0;
        let tiles: Vec<AnyElement> = attachments
            .iter()
            .map(|attachment| match attachment.kind {
                AttachmentKind::Image => {
                    let tile = match self.state.attachment_preview(attachment) {
                        Some(bytes) => {
                            let image =
                                self.image_for(&attachment.id, &attachment.mime_type, &bytes);
                            thumbnail(image, TRANSCRIPT_THUMBNAIL, tokens).into_any_element()
                        }
                        // Still on its way, or it could not be fetched: a placeholder of the same
                        // size, so the message does not change height when the image arrives.
                        None => placeholder(
                            &attachment.name,
                            self.state.attachment_failed(attachment),
                            tokens,
                        )
                        .into_any_element(),
                    };
                    // A button that opens the image large (IMG1); `position` counts images only.
                    let (open, at) = (message.clone(), position);
                    position += 1;
                    let id = SharedString::from(format!("message-image-{}-{at}", message.as_str()));
                    let focus = self
                        .thumbnail_focus
                        .entry(id.clone())
                        .or_insert_with(|| cx.focus_handle().tab_stop(true))
                        .clone();
                    div()
                        .id(id)
                        .test_support()
                        .track_focus(&focus)
                        .role(Role::Button)
                        .aria_label(format!("Preview {}", attachment.name))
                        .tab_stop(true)
                        .flex_none()
                        .cursor_pointer()
                        .rounded_lg()
                        .hover(|s| s.opacity(0.85))
                        .focus_visible(|s| s.border_2().border_color(tokens.primary))
                        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                            this.open_image(&open, at, event.is_keyboard(), window, cx)
                        }))
                        .child(tile)
                        .into_any_element()
                }
                AttachmentKind::File => {
                    file_chip(&attachment.name, attachment.size_bytes, tokens).into_any_element()
                }
            })
            .collect();
        Some(
            div()
                .flex()
                .flex_wrap()
                .justify_end()
                .gap_2()
                .max_w(relative(0.8))
                .children(tiles),
        )
    }
}

fn thumbnail(image: Arc<Image>, side: f32, tokens: &Tokens) -> Div {
    div()
        .size(px(side))
        .flex_none()
        .rounded_lg()
        .overflow_hidden()
        .border_1()
        .border_color(tokens.border)
        .child(
            img(ImageSource::Image(image))
                .size_full()
                .object_fit(ObjectFit::Cover),
        )
}

fn placeholder(name: &str, failed: bool, tokens: &Tokens) -> Div {
    div()
        .size(px(TRANSCRIPT_THUMBNAIL))
        .flex_none()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_1()
        .p_2()
        .rounded_lg()
        .border_1()
        .border_color(tokens.border)
        .bg(tokens.muted)
        .text_xs()
        .text_color(tokens.muted_foreground)
        .child(Icon::new(FileIcon::FileImage).small())
        .child(div().max_w_full().truncate().child(name.to_owned()))
        .child(if failed {
            "Could not load"
        } else {
            "Loading…"
        })
}

fn file_chip(name: &str, size: u64, tokens: &Tokens) -> Div {
    div()
        .h(px(THUMBNAIL))
        .max_w(px(220.))
        .flex_none()
        .flex()
        .items_center()
        .gap_2()
        .px_3()
        .rounded_lg()
        .border_1()
        .border_color(tokens.border)
        .bg(tokens.muted)
        .child(Icon::new(FileIcon::FileText).small())
        .child(
            div()
                .min_w_0()
                .flex()
                .flex_col()
                .child(div().text_sm().truncate().child(name.to_owned()))
                .child(
                    div()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(format_bytes(size)),
                ),
        )
}

/// The paperclip in the composer's footer.
pub(super) fn attach_button(cx: &mut Context<Workspace>) -> impl IntoElement {
    Button::new("attach")
        .ghost()
        .small()
        .icon(Icon::new(FileIcon::Paperclip))
        .tooltip("Attach files")
        .on_click(cx.listener(|this, _, _, cx| this.pick_attachments(cx)))
}
