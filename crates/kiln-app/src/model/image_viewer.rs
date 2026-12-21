//! The enlarged view of an image a sent message carries (ticket IMG1).
//!
//! The model holds only *which* image is open: the thread, the message and the position among
//! that message's images (not an attachment id, which a just-sent message changes when the
//! server's copy replaces it). What to draw is read from the transcript and the thumbnails' own
//! cache, so a replaced or removed message needs no bookkeeping.

use std::sync::Arc;

use super::attachments::{AttachmentKind, MessageAttachment, Preview};
use super::{AppState, Command, ItemId, ItemKind, ThreadId};

/// The image that is open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OpenImage {
    thread: ThreadId,
    message: ItemId,
    position: usize,
}

/// How far the open image has come.
#[derive(Clone, Debug, PartialEq)]
pub enum ImageState {
    Loading,
    Ready { bytes: Arc<[u8]>, mime_type: String },
    Failed(String),
}

/// What to draw for the open image.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageView {
    /// The attachment's id: what a decoded copy of the bytes is cached under.
    pub id: String,
    pub name: String,
    /// Zero-based place among the message's images.
    pub position: usize,
    pub count: usize,
    pub state: ImageState,
}

impl AppState {
    /// The images of a message, in message order (files and other types are not stepped to).
    fn message_images(&self, thread: &ThreadId, message: &ItemId) -> Vec<MessageAttachment> {
        match self.transcript(thread).get(message).map(|item| &item.kind) {
            Some(ItemKind::UserMessage { attachments, .. }) => attachments
                .iter()
                .filter(|a| a.kind == AttachmentKind::Image)
                .cloned()
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Opens the `position`th image of a message of the open thread.
    pub fn open_image(&mut self, message: &ItemId, position: usize) {
        let Some(thread) = self.selected.clone() else {
            return;
        };
        if position < self.message_images(&thread, message).len() {
            self.image_viewer = Some(OpenImage {
                thread,
                message: message.clone(),
                position,
            });
        }
    }

    /// The next image (`1`) or the previous (`-1`), wrapping at the ends.
    pub fn step_image(&mut self, delta: isize) {
        let Some(open) = self.image_viewer.clone() else {
            return;
        };
        let count = self.message_images(&open.thread, &open.message).len();
        if count == 0 {
            return;
        }
        let position = (open.position as isize + delta).rem_euclid(count as isize) as usize;
        if let Some(open) = &mut self.image_viewer {
            open.position = position;
        }
    }

    pub fn close_image(&mut self) {
        self.image_viewer = None;
    }

    /// The open image, for the viewer to draw. `None` when nothing is open, or when what was open
    /// no longer exists in the selected thread.
    pub fn image_view(&self) -> Option<ImageView> {
        let open = self.image_viewer.as_ref()?;
        if self.selected.as_ref() != Some(&open.thread) {
            return None;
        }
        let images = self.message_images(&open.thread, &open.message);
        let attachment = images.get(open.position)?;
        let state = match (
            self.attachment_preview(attachment),
            self.previews.get(&attachment.id),
        ) {
            (Some(bytes), _) => ImageState::Ready {
                bytes,
                mime_type: attachment.mime_type.clone(),
            },
            (None, Some(Preview::Failed(error))) => ImageState::Failed(error.clone()),
            _ => ImageState::Loading,
        };
        Some(ImageView {
            id: attachment.id.clone(),
            name: attachment.name.clone(),
            position: open.position,
            count: images.len(),
            state,
        })
    }

    /// Asks again for an image that failed to load: the load to run. `None` for any other state.
    pub fn retry_image(&mut self) -> Option<Command> {
        let open = self.image_viewer.clone()?;
        let attachment = self
            .message_images(&open.thread, &open.message)
            .into_iter()
            .nth(open.position)?;
        if !matches!(self.previews.get(&attachment.id), Some(Preview::Failed(_))) {
            return None;
        }
        self.previews
            .insert(attachment.id.clone(), Preview::Loading);
        Some(Command::LoadAttachment {
            thread_id: open.thread,
            attachment,
        })
    }
}
