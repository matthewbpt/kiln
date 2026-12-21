//! Files and images a person adds to the message they are writing, and the ones a sent message
//! carries (spec: `docs/reference/attachments.md`). Kept apart from the composer's text so the
//! other composer features (mentions, slash commands, the queue) can build beside it.
//!
//! The rules (what may be attached, the limits) are `kiln_client::attachments`'s; this module
//! holds the list a thread's composer has, and what the transcript shows for a sent message.

use std::sync::Arc;

use kiln_client::attachments::{self as rules, Classified, OutgoingAttachment};
use kiln_protocol::orchestration::ChatAttachment;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentKind {
    /// Sent to the agent as an image, and drawn as a thumbnail.
    Image,
    /// Saved on the server; the agent is told where. Drawn as a chip.
    File,
}

impl AttachmentKind {
    pub fn from_wire(kind: &str) -> Self {
        if kind == "image" {
            Self::Image
        } else {
            Self::File
        }
    }
}

/// Which composer a file is for, fixed when it is added: reading a file takes a moment, and the
/// user may have opened another thread by then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposerTarget {
    Thread(super::ThreadId),
    /// The new-thread page.
    Draft,
    Nothing,
}

/// One file waiting in the composer.
#[derive(Clone, Debug, PartialEq)]
pub struct ComposerAttachment {
    /// Local to this composer: names the chip a person removes.
    pub id: u64,
    pub name: String,
    /// The type it will be uploaded as.
    pub mime_type: String,
    pub kind: AttachmentKind,
    pub bytes: Arc<[u8]>,
}

impl ComposerAttachment {
    pub fn size(&self) -> u64 {
        self.bytes.len() as u64
    }
}

/// The attachments of one composer (a thread's, or the new-thread page's).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ComposerAttachments {
    items: Vec<ComposerAttachment>,
}

/// Ids are unique across every composer, so a view can key what it draws by them.
fn next_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl ComposerAttachments {
    pub fn items(&self) -> &[ComposerAttachment] {
        &self.items
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Adds a file. The same bytes under the same name and type are not added twice (a repeated
    /// paste). `Err` says why the file cannot be attached.
    pub fn add(&mut self, name: &str, mime_type: &str, bytes: Arc<[u8]>) -> Result<u64, String> {
        let classified = rules::check(name, mime_type, bytes.len() as u64)?;
        let (kind, mime) = match classified.clone() {
            Classified::Image(mime) => (AttachmentKind::Image, mime),
            Classified::File(mime) => (AttachmentKind::File, mime),
            Classified::Unsupported => unreachable!("check refuses them"),
        };
        if let Some(same) = self
            .items
            .iter()
            .find(|a| a.name == name && a.mime_type == mime && a.bytes == bytes)
        {
            return Ok(same.id);
        }
        let existing: Vec<(Classified, u64)> = self
            .items
            .iter()
            .map(|a| {
                let classified = match a.kind {
                    AttachmentKind::Image => Classified::Image(a.mime_type.clone()),
                    AttachmentKind::File => Classified::File(a.mime_type.clone()),
                };
                (classified, a.size())
            })
            .collect();
        rules::fits(&existing, &(classified, bytes.len() as u64))?;
        let id = next_id();
        self.items.push(ComposerAttachment {
            id,
            name: name.to_owned(),
            mime_type: mime,
            kind,
            bytes,
        });
        Ok(id)
    }

    pub fn remove(&mut self, id: u64) {
        self.items.retain(|a| a.id != id);
    }

    /// What to upload for a send.
    pub fn outgoing(&self) -> Vec<OutgoingAttachment> {
        self.items
            .iter()
            .map(|a| OutgoingAttachment {
                name: a.name.clone(),
                mime_type: a.mime_type.clone(),
                bytes: a.bytes.clone(),
            })
            .collect()
    }

    /// Empties the composer for a send: what to upload, and what the transcript shows meanwhile.
    pub fn take(&mut self) -> (Vec<OutgoingAttachment>, Vec<MessageAttachment>) {
        let outgoing = self.outgoing();
        let items = std::mem::take(&mut self.items);
        let shown = items
            .into_iter()
            .map(|a| MessageAttachment {
                id: format!("local-{}", a.id),
                name: a.name,
                mime_type: a.mime_type,
                size_bytes: a.bytes.len() as u64,
                kind: a.kind,
                local: Some(a.bytes),
            })
            .collect();
        (outgoing, shown)
    }
}

/// An attachment of a message in the transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct MessageAttachment {
    /// The server's attachment id (`local-N` until the server has the message).
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub kind: AttachmentKind,
    /// The bytes, when this computer sent them or has fetched them.
    pub local: Option<Arc<[u8]>>,
}

impl From<&ChatAttachment> for MessageAttachment {
    fn from(attachment: &ChatAttachment) -> Self {
        Self {
            id: attachment.id.to_string(),
            name: attachment.name.clone(),
            mime_type: attachment.mime_type.clone(),
            size_bytes: attachment.size_bytes,
            kind: AttachmentKind::from_wire(&attachment.kind),
            local: None,
        }
    }
}

impl MessageAttachment {
    /// Whether a thumbnail still has to be fetched from the server.
    pub fn needs_fetch(&self) -> bool {
        self.kind == AttachmentKind::Image && self.local.is_none() && !self.id.starts_with("local-")
    }
}

/// The server's copy of a message replaces the one shown while it was sent: keep the bytes this
/// computer already has, so the thumbnails do not blink. The server keeps the order, so the
/// attachment at the same place with the same name and size is the same picture; one that moved
/// falls back to the first unclaimed match by name and size.
pub fn carry_local_bytes(shown: &[MessageAttachment], incoming: &mut [MessageAttachment]) {
    let same = |s: &MessageAttachment, a: &MessageAttachment| {
        s.name == a.name && s.size_bytes == a.size_bytes
    };
    let mut claimed = vec![false; shown.len()];
    let mut matched: Vec<Option<usize>> = vec![None; incoming.len()];
    for (ix, attachment) in incoming.iter().enumerate() {
        if attachment.local.is_none() && shown.get(ix).is_some_and(|s| same(s, attachment)) {
            claimed[ix] = true;
            matched[ix] = Some(ix);
        }
    }
    for (ix, attachment) in incoming.iter().enumerate() {
        if attachment.local.is_none() && matched[ix].is_none() {
            matched[ix] = shown
                .iter()
                .enumerate()
                .find(|(at, s)| !claimed[*at] && same(s, attachment))
                .map(|(at, _)| {
                    claimed[at] = true;
                    at
                });
        }
    }
    for (attachment, from) in incoming.iter_mut().zip(matched) {
        if let Some(from) = from {
            attachment.local = shown[from].local.clone();
        }
    }
}

/// What the app has of an image it showed a thumbnail for.
#[derive(Clone, Debug, PartialEq)]
pub enum Preview {
    Loading,
    Ready(Arc<[u8]>),
    Failed(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(content: &[u8]) -> Arc<[u8]> {
        Arc::from(content)
    }

    #[test]
    fn a_file_is_added_once_whatever_the_number_of_pastes() {
        let mut list = ComposerAttachments::default();
        let first = list.add("a.png", "image/png", bytes(b"png")).unwrap();
        let again = list.add("a.png", "image/png", bytes(b"png")).unwrap();
        assert_eq!(first, again);
        list.add("a.png", "image/png", bytes(b"other")).unwrap();
        assert_eq!(list.items().len(), 2);
    }

    #[test]
    fn a_file_the_server_would_refuse_is_refused_here_with_a_reason() {
        let mut list = ComposerAttachments::default();
        assert!(
            list.add("x.bmp", "image/bmp", bytes(b"bmp"))
                .unwrap_err()
                .contains("cannot be sent")
        );
        assert!(
            list.add("e.txt", "text/plain", bytes(b""))
                .unwrap_err()
                .contains("empty")
        );
        let big: Arc<[u8]> = Arc::from(vec![0u8; 10 * 1024 * 1024 + 1]);
        assert!(
            list.add("big.png", "image/png", big.clone())
                .unwrap_err()
                .contains("10 MB")
        );
        // The same size is fine for a file (50 MB limit).
        assert!(list.add("big.bin", "application/octet-stream", big).is_ok());
        assert_eq!(list.items().len(), 1);
    }

    #[test]
    fn an_untyped_drag_is_typed_by_its_extension_and_svg_is_a_file() {
        let mut list = ComposerAttachments::default();
        list.add("photo.JPG", "", bytes(b"jpg")).unwrap();
        list.add("logo.svg", "image/svg+xml", bytes(b"<svg/>"))
            .unwrap();
        let kinds: Vec<_> = list
            .items()
            .iter()
            .map(|a| (a.mime_type.as_str(), a.kind))
            .collect();
        assert_eq!(
            kinds,
            [
                ("image/jpeg", AttachmentKind::Image),
                ("image/svg+xml", AttachmentKind::File)
            ]
        );
    }

    #[test]
    fn taking_empties_the_list_and_describes_the_message_for_the_transcript() {
        let mut list = ComposerAttachments::default();
        let id = list.add("a.png", "image/png", bytes(b"png")).unwrap();
        list.add("n.txt", "text/plain", bytes(b"hello")).unwrap();
        list.remove(id);
        let (outgoing, shown) = list.take();
        assert!(list.is_empty());
        assert_eq!(outgoing.len(), 1);
        assert_eq!(outgoing[0].name, "n.txt");
        assert_eq!(shown[0].kind, AttachmentKind::File);
        assert_eq!(shown[0].size_bytes, 5);
        assert!(shown[0].id.starts_with("local-"));
        assert!(!shown[0].needs_fetch());
    }

    #[test]
    fn the_servers_copy_of_a_message_keeps_the_bytes_already_shown() {
        let mut list = ComposerAttachments::default();
        list.add("a.png", "image/png", bytes(b"png")).unwrap();
        let (_, shown) = list.take();
        let mut incoming = vec![MessageAttachment {
            id: "thread-1-abc".into(),
            name: "a.png".into(),
            mime_type: "image/png".into(),
            size_bytes: 3,
            kind: AttachmentKind::Image,
            local: None,
        }];
        assert!(incoming[0].needs_fetch());
        carry_local_bytes(&shown, &mut incoming);
        assert_eq!(incoming[0].local.as_deref(), Some(&b"png"[..]));
        assert!(!incoming[0].needs_fetch());
    }

    #[test]
    fn two_attachments_alike_in_name_and_size_each_keep_their_own_bytes() {
        let mut list = ComposerAttachments::default();
        list.add("shot.png", "image/png", bytes(b"aaa")).unwrap();
        list.add("shot.png", "image/png", bytes(b"bbb")).unwrap();
        let (_, shown) = list.take();
        let from_server = |id: &str| MessageAttachment {
            id: id.into(),
            name: "shot.png".into(),
            mime_type: "image/png".into(),
            size_bytes: 3,
            kind: AttachmentKind::Image,
            local: None,
        };
        let mut incoming = vec![from_server("t-1"), from_server("t-2")];
        carry_local_bytes(&shown, &mut incoming);
        assert_eq!(incoming[0].local.as_deref(), Some(&b"aaa"[..]));
        assert_eq!(incoming[1].local.as_deref(), Some(&b"bbb"[..]));
    }
}
